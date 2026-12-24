//! `fav`: fleet-wide starred and pinned files and folders stored in `favorites.toml`.
//!
//! `favorites.toml` sits beside `policy.toml` as a shared, mergeable document. Every mutable field
//! carries its own `(updated_at, updated_on)` stamp so two nodes editing different fields of the
//! same entry while apart keep both edits when they exchange the file, and removals are stamped
//! tombstones kept for 90 days. Merging is a join-semilattice: commutative, associative, and
//! idempotent.
//!
//! Unlike `devices.toml`, favourites have no bearing on access control, so any node that changes the
//! list pushes it to reachable peers with node authority and `fleet.sync` carries it without
//! owner-only restrictions. Every incoming file is strictly validated and size-bounded on receipt,
//! and `fav.list` omits entries outside the caller's `paths`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use legion_core::config::{Document, parse, write_atomically};
use legion_core::policy::{OWNER, Principal};
use legion_core::proto::{Effect, ErrorBody, ErrorCode};
use legion_core::{Access, Call, Ctx, Door, Node, Paths, Registry, ToolError};
use legion_os::OsError;
use legion_os::lock::{FileLock, LockMode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use toml_edit::{DocumentMut, Item, Table, value};

use crate::device::registry::{FleetPushOutcome, fleet_peer_names, push_timeout_s};

/// Schema version of `favorites.toml`.
pub const FAVORITES_VERSION: u32 = 1;

/// Maximum serialized size of `favorites.toml` accepted from any peer or written locally (4 MiB).
pub const MAX_FAVORITES_BYTES: usize = 4 * 1024 * 1024;

/// Safety ceiling when leniently loading an existing local `favorites.toml` from disk so an
/// over-limit local file can always be read, compacted, and recovered without wedging `fav.*`.
const MAX_LOCAL_DISK_FAVORITES_BYTES: usize = 64 * 1024 * 1024;

/// Maximum number of live favourite entries a person may add locally with `fav.add`.
pub const MAX_LOCAL_LIVE_FAVORITES: usize = 1000;

/// Alias for [`MAX_LOCAL_LIVE_FAVORITES`].
pub const MAX_LIVE_FAVORITES: usize = MAX_LOCAL_LIVE_FAVORITES;

/// Historical constant for live entries; merges are bounded only by [`MAX_FAVORITES_BYTES`].
pub const MAX_RECEIVED_LIVE_FAVORITES: usize = 2000;

/// Maximum number of tombstone records retained after compaction.
pub const MAX_RECEIVED_TOMBSTONES: usize = 4000;

/// Alias for [`MAX_RECEIVED_TOMBSTONES`].
pub const MAX_REMOVED_FAVORITES: usize = MAX_RECEIVED_TOMBSTONES;

/// Days a removal tombstone is retained before automatic pruning.
pub const TOMBSTONE_RETENTION_DAYS: i64 = 90;

/// Maximum forward clock skew tolerated on received entries and tombstones (24 hours).
pub const MAX_FUTURE_SKEW_SECS: i64 = 24 * 60 * 60;

/// Maximum individual future-timestamp warnings emitted per merge before summarising the rest.
const MAX_INDIVIDUAL_FUTURE_WARNINGS: usize = 20;

/// Maximum byte length of a stored favourite path.
pub const MAX_PATH_BYTES: usize = 4096;

/// Maximum Unicode scalar values in a favourite's optional display label.
pub const MAX_LABEL_CHARS: usize = 120;

/// Per-peer timeout used when pushing `favorites.toml` after a local mutation.
const FAV_PUSH_TIMEOUT_S: f64 = 5.0;

/// Minimum interval between consecutive automatic favourites pushes on the same node.
const FAV_PUSH_MIN_INTERVAL: Duration = Duration::from_millis(500);

/// Maximum time to wait for `<state_dir>/sync/favorites.lock`.
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Shorter lock wait used by node-side path-change maintenance (`fs.move`, `fs.remove`, stream
/// `rename`, identity following) so a busy favourites lock never stalls a completed file operation.
const PATH_CHANGE_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// Registers `fav.list`, `fav.add`, `fav.set`, `fav.remove` and `favorites.toml`.
pub fn register(registry: &mut Registry) {
    registry.add_document::<FavoritesFile>();
    registry.add_fn(
        "fav.list",
        Effect::Read,
        "List fleet-wide starred and pinned files and folders from `favorites.toml`. Filter by `machine` or `pinned`. Returns `{id, machine, path, kind, category?, label?, pinned, added_at, added_by}` and, cheaply, `exists` and `gone?` (`bin`, `volume`, or `missing`) for entries on this node. Omits entries outside the caller's `paths`.",
        list,
    );
    registry.add_fn(
        "fav.add",
        Effect::Write,
        "Star (and optionally pin) a file or folder in the fleet-wide `favorites.toml` list and push the update to reachable peers. `machine` defaults to this node; an entry may name any fleet machine. Adding a path that is already starred updates its label or pin flag instead of creating a duplicate.",
        add,
    );
    registry.add_fn(
        "fav.set",
        Effect::Write,
        "Update a favourite's optional `label` (pass an empty string to clear it) or `pinned` flag in `favorites.toml` and push the update to reachable peers.",
        set,
    );
    registry.add_fn(
        "fav.remove",
        Effect::Write,
        "Remove a favourite by `id`, recording a stamped 90-day tombstone in `favorites.toml` and pushing the update to reachable peers.",
        remove,
    );
}

/// Whether a favourite points to a file or a directory.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FavoriteKind {
    /// A regular file.
    File,
    /// A directory / folder.
    Dir,
}

/// On-disk `favorites.toml` shared document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FavoritesFile {
    /// Schema version (`1`).
    #[serde(default = "default_version")]
    pub version: u32,
    /// Live starred/pinned entries keyed by stable favourite `id`.
    #[serde(default)]
    pub entries: BTreeMap<String, FavoriteRecord>,
    /// Stamped removal tombstones keyed by `id`, kept for 90 days.
    #[serde(default)]
    pub removed: BTreeMap<String, FavoriteTombstone>,
}

fn default_version() -> u32 {
    FAVORITES_VERSION
}

impl Default for FavoritesFile {
    fn default() -> Self {
        Self {
            version: FAVORITES_VERSION,
            entries: BTreeMap::new(),
            removed: BTreeMap::new(),
        }
    }
}

/// One live entry stored in `favorites.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FavoriteRecord {
    /// Fleet machine that holds `path`.
    pub machine: String,
    /// Absolute or `~`-prefixed path on `machine`.
    pub path: String,
    /// Whether this entry is a file or directory.
    pub kind: FavoriteKind,
    /// Optional human-readable label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Whether this favourite is pinned to the top of Files.
    #[serde(default)]
    pub pinned: bool,
    /// RFC 3339 UTC timestamp when first added.
    pub added_at: String,
    /// Principal that originally added this entry.
    pub added_by: String,
    /// Latest RFC 3339 UTC timestamp of any change to this entry.
    pub updated_at: String,
    /// Node that recorded `updated_at`.
    pub updated_on: String,
    /// RFC 3339 UTC timestamp of the latest `label` change.
    pub label_updated_at: String,
    /// Node that recorded `label_updated_at`.
    pub label_updated_on: String,
    /// RFC 3339 UTC timestamp of the latest `pinned` change.
    pub pinned_updated_at: String,
    /// Node that recorded `pinned_updated_on`.
    pub pinned_updated_on: String,
}

/// Compact stamped tombstone stored under `[removed.<id>]` in `favorites.toml`.
///
/// Carries only the removal timestamp and writing node (never paths, labels, or embedded entries)
/// so removed favourites leave no private metadata behind and tombstones stay compact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FavoriteTombstone {
    /// RFC 3339 UTC timestamp when removed.
    pub removed_at: String,
    /// Node that recorded the removal.
    pub removed_on: String,
}

impl Document for FavoritesFile {
    const FILE: &'static str = "favorites.toml";

    fn validate(&self) -> Result<(), String> {
        if self.version != FAVORITES_VERSION {
            return Err(format!(
                "unsupported favorites.toml version {} (expected {FAVORITES_VERSION})",
                self.version
            ));
        }
        for (id, entry) in &self.entries {
            validate_id(id)?;
            if self.removed.contains_key(id) {
                return Err(format!(
                    "favourite id {id:?} appears in both [entries] and [removed]"
                ));
            }
            validate_record(id, entry)?;
        }
        for (id, tomb) in &self.removed {
            validate_id(id)?;
            validate_utc_timestamp(&tomb.removed_at)
                .map_err(|reason| format!("removed {id:?}: removed_at: {reason}"))?;
            validate_node_stamp(&tomb.removed_on)
                .map_err(|reason| format!("removed {id:?}: removed_on: {reason}"))?;
        }
        Ok(())
    }
}

fn validate_record(id: &str, entry: &FavoriteRecord) -> Result<(), String> {
    validate_machine_name(&entry.machine)
        .map_err(|reason| format!("entry {id:?}: machine {:?}: {reason}", entry.machine))?;
    validate_stored_path(&entry.path).map_err(|reason| format!("entry {id:?}: path: {reason}"))?;
    if let Some(ref label) = entry.label {
        validate_label(label).map_err(|reason| format!("entry {id:?}: label: {reason}"))?;
    }
    Principal::try_from(entry.added_by.clone())
        .map_err(|reason| format!("entry {id:?}: added_by: {reason}"))?;
    validate_utc_timestamp(&entry.added_at)
        .map_err(|reason| format!("entry {id:?}: added_at: {reason}"))?;
    validate_utc_timestamp(&entry.updated_at)
        .map_err(|reason| format!("entry {id:?}: updated_at: {reason}"))?;
    validate_node_stamp(&entry.updated_on)
        .map_err(|reason| format!("entry {id:?}: updated_on: {reason}"))?;
    validate_utc_timestamp(&entry.label_updated_at)
        .map_err(|reason| format!("entry {id:?}: label_updated_at: {reason}"))?;
    validate_node_stamp(&entry.label_updated_on)
        .map_err(|reason| format!("entry {id:?}: label_updated_on: {reason}"))?;
    validate_utc_timestamp(&entry.pinned_updated_at)
        .map_err(|reason| format!("entry {id:?}: pinned_updated_at: {reason}"))?;
    validate_node_stamp(&entry.pinned_updated_on)
        .map_err(|reason| format!("entry {id:?}: pinned_updated_on: {reason}"))?;
    Ok(())
}

fn record_to_toml_table(rec: &FavoriteRecord) -> Table {
    let mut t = Table::new();
    t["machine"] = value(rec.machine.as_str());
    t["path"] = value(rec.path.as_str());
    t["kind"] = value(match rec.kind {
        FavoriteKind::File => "file",
        FavoriteKind::Dir => "dir",
    });
    if let Some(ref label) = rec.label {
        t["label"] = value(label.as_str());
    }
    t["pinned"] = value(rec.pinned);
    t["added_at"] = value(rec.added_at.as_str());
    t["added_by"] = value(rec.added_by.as_str());
    t["updated_at"] = value(rec.updated_at.as_str());
    t["updated_on"] = value(rec.updated_on.as_str());
    t["label_updated_at"] = value(rec.label_updated_at.as_str());
    t["label_updated_on"] = value(rec.label_updated_on.as_str());
    t["pinned_updated_at"] = value(rec.pinned_updated_at.as_str());
    t["pinned_updated_on"] = value(rec.pinned_updated_on.as_str());
    t
}

impl FavoritesFile {
    /// Serializes this document deterministically as canonical TOML.
    pub fn to_toml_string(&self) -> String {
        let mut doc = DocumentMut::new();
        doc["version"] = value(i64::from(self.version));
        if !self.entries.is_empty() {
            let mut entries_table = Table::new();
            entries_table.set_implicit(true);
            for (id, rec) in &self.entries {
                entries_table.insert(id, Item::Table(record_to_toml_table(rec)));
            }
            doc.insert("entries", Item::Table(entries_table));
        }
        if !self.removed.is_empty() {
            let mut removed_table = Table::new();
            removed_table.set_implicit(true);
            for (id, tomb) in &self.removed {
                let mut t = Table::new();
                t["removed_at"] = value(tomb.removed_at.as_str());
                t["removed_on"] = value(tomb.removed_on.as_str());
                removed_table.insert(id, Item::Table(t));
            }
            doc.insert("removed", Item::Table(removed_table));
        }
        doc.to_string()
    }

    /// The bytes the entries and tombstones take in [`Self::to_toml_string`]. Each is a table of
    /// its own there, so the parts of a document add up to the whole.
    fn tables_toml_len(&self) -> usize {
        self.to_toml_string().len() - FavoritesFile::default().to_toml_string().len()
    }

    /// No less than the bytes [`Self::to_toml_string`] takes, without building them: every listing
    /// asks whether a file of thousands of entries fits, and it nearly always does by far.
    fn toml_len_at_most(&self) -> usize {
        // A table's header and its keys, with what goes around their values, and the longest escape
        // a byte can take (`\u0001`).
        const LIVE: usize = 384;
        const REMOVED: usize = 96;
        const ESCAPED: usize = 6;
        let live = self.entries.iter().map(|(id, rec)| {
            let FavoriteRecord {
                machine,
                path,
                kind: _,
                label,
                pinned: _,
                added_at,
                added_by,
                updated_at,
                updated_on,
                label_updated_at,
                label_updated_on,
                pinned_updated_at,
                pinned_updated_on,
            } = rec;
            let texts = id.len()
                + machine.len()
                + path.len()
                + label.as_ref().map_or(0, String::len)
                + added_at.len()
                + added_by.len()
                + updated_at.len()
                + updated_on.len()
                + label_updated_at.len()
                + label_updated_on.len()
                + pinned_updated_at.len()
                + pinned_updated_on.len();
            LIVE + texts * ESCAPED
        });
        let removed = self.removed.iter().map(|(id, tomb)| {
            REMOVED + (id.len() + tomb.removed_at.len() + tomb.removed_on.len()) * ESCAPED
        });
        REMOVED + live.chain(removed).sum::<usize>()
    }
}

/// Returns the error for a `favorites.toml` document exceeding [`MAX_FAVORITES_BYTES`].
pub fn favorites_size_limit_error(actual_bytes: usize) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::InvalidArgs,
        format!(
            "favorites.toml exceeds the {MAX_FAVORITES_BYTES} byte limit ({actual_bytes} bytes)."
        ),
    )
    .with_hint("Remove unused favourites so favorites.toml stays within its size limit.")
}

/// Parses and validates raw `favorites.toml` bytes, enforcing [`MAX_FAVORITES_BYTES`].
pub fn parse_favorites_bytes(path: &Path, bytes: &[u8]) -> Result<FavoritesFile, ErrorBody> {
    if bytes.len() > MAX_FAVORITES_BYTES {
        return Err(favorites_size_limit_error(bytes.len()));
    }
    parse::<FavoritesFile>(path, bytes)
}

/// Merges two `favorites.toml` documents as a pure join-semilattice with compact tombstones and
/// zero trimming during merge.
///
/// Each favourite `id` is ordered first by its **incarnation** `(stamp, is_removed)` (where a live
/// entry's incarnation stamp is `(added_at, added_by)` and a tombstone's is `(removed_at,
/// removed_on)`, breaking exact timestamp ties in favour of `removed`):
/// - A strictly newer incarnation (a removal newer than an add, or a re-add newer than a removal)
///   replaces the older incarnation completely, so tombstones need not store any entry fields.
/// - Two live copies of the **same** incarnation merge their `base`, `label`, `pinned`, and
///   `updated` registers independently by per-field LWW total order, preserving concurrent edits
///   to different fields made while offline.
///
/// Because incarnations form a total order and equal-incarnation merges are per-field joins,
/// commutativity, associativity, and idempotence hold for all inputs without embedding removed
/// paths or labels in tombstones.
pub fn merge_favorites(a: &FavoritesFile, b: &FavoritesFile) -> FavoritesFile {
    let mut all_ids = std::collections::BTreeSet::new();
    for id in a
        .entries
        .keys()
        .chain(b.entries.keys())
        .chain(a.removed.keys())
        .chain(b.removed.keys())
    {
        all_ids.insert(id.as_str());
    }

    let mut out = FavoritesFile {
        version: FAVORITES_VERSION,
        entries: BTreeMap::new(),
        removed: BTreeMap::new(),
    };

    for id in all_ids {
        let state_a = incarnation_state(a, id);
        let state_b = incarnation_state(b, id);
        let merged = match (state_a, state_b) {
            (Some(sa), Some(sb)) => merge_incarnation(sa, sb),
            (Some(sa), None) => sa,
            (None, Some(sb)) => sb,
            (None, None) => continue,
        };
        match merged {
            Incarnation::Live(rec) => {
                out.entries.insert(id.to_owned(), *rec);
            }
            Incarnation::Removed(tomb) => {
                out.removed.insert(id.to_owned(), tomb);
            }
        }
    }

    out
}

#[derive(Clone, Debug)]
enum Incarnation {
    Live(Box<FavoriteRecord>),
    Removed(FavoriteTombstone),
}

fn incarnation_state(file: &FavoritesFile, id: &str) -> Option<Incarnation> {
    if let Some(rec) = file.entries.get(id) {
        Some(Incarnation::Live(Box::new(rec.clone())))
    } else {
        file.removed.get(id).cloned().map(Incarnation::Removed)
    }
}

fn incarnation_key(s: &Incarnation) -> (i128, bool, &str, &str) {
    match s {
        Incarnation::Live(rec) => {
            let (nanos, at, on) = stamp_key(&rec.added_at, &rec.added_by);
            (nanos, false, on, at)
        }
        Incarnation::Removed(tomb) => {
            let (nanos, at, on) = stamp_key(&tomb.removed_at, &tomb.removed_on);
            (nanos, true, on, at)
        }
    }
}

fn merge_incarnation(a: Incarnation, b: Incarnation) -> Incarnation {
    match incarnation_key(&a).cmp(&incarnation_key(&b)) {
        std::cmp::Ordering::Greater => a,
        std::cmp::Ordering::Less => b,
        std::cmp::Ordering::Equal => match (a, b) {
            (Incarnation::Live(ra), Incarnation::Live(rb)) => {
                Incarnation::Live(Box::new(merge_record_fields(&ra, &rb)))
            }
            (Incarnation::Removed(ta), Incarnation::Removed(_)) => Incarnation::Removed(ta),
            // Impossible because `is_removed` is part of the total key.
            (Incarnation::Removed(t), Incarnation::Live(_))
            | (Incarnation::Live(_), Incarnation::Removed(t)) => Incarnation::Removed(t),
        },
    }
}

/// Filters out received entries and tombstones stamped more than 24 hours ahead of `now` (floored
/// by the build time), returning the accepted subset plus human-readable warnings for anything
/// skipped. Valid entries in the same document are still accepted.
pub fn sanitize_received_favorites(
    incoming: &FavoritesFile,
    now: Timestamp,
) -> (FavoritesFile, Vec<String>) {
    let ref_now = now.max(build_time_floor());
    let max_nanos = ref_now
        .as_nanosecond()
        .saturating_add(i128::from(MAX_FUTURE_SKEW_SECS) * 1_000_000_000);
    let is_future = |ts: &str| {
        ts.parse::<Timestamp>()
            .is_ok_and(|parsed| parsed.as_nanosecond() > max_nanos)
    };

    let mut accepted = FavoritesFile {
        version: incoming.version,
        entries: BTreeMap::new(),
        removed: BTreeMap::new(),
    };
    let mut warnings = Vec::new();
    let mut skipped_extra = 0usize;

    for (id, entry) in &incoming.entries {
        let future_entry = is_future(&entry.added_at)
            || is_future(&entry.updated_at)
            || is_future(&entry.label_updated_at)
            || is_future(&entry.pinned_updated_at);
        if future_entry {
            if warnings.len() < MAX_INDIVIDUAL_FUTURE_WARNINGS {
                warnings.push(format!(
                    "Skipped favourite {id} ({}:{}): timestamp is more than 24 hours in the future.",
                    entry.machine, entry.path
                ));
            } else {
                skipped_extra += 1;
            }
        } else {
            accepted.entries.insert(id.clone(), entry.clone());
        }
    }

    for (id, tomb) in &incoming.removed {
        if is_future(&tomb.removed_at) {
            if warnings.len() < MAX_INDIVIDUAL_FUTURE_WARNINGS {
                warnings.push(format!(
                    "Skipped favourite removal tombstone {id}: timestamp is more than 24 hours in the future."
                ));
            } else {
                skipped_extra += 1;
            }
        } else {
            accepted.removed.insert(id.clone(), tomb.clone());
        }
    }

    if skipped_extra > 0 {
        warnings.push(format!(
            "Skipped {skipped_extra} additional favourites or tombstones stamped more than 24 hours in the future."
        ));
    }

    (accepted, warnings)
}

fn stamp_key<'a>(at: &'a str, on: &'a str) -> (i128, &'a str, &'a str) {
    let nanos = at
        .parse::<Timestamp>()
        .map(Timestamp::as_nanosecond)
        .unwrap_or(i128::MIN);
    (nanos, at, on)
}

fn merge_record_fields(a: &FavoriteRecord, b: &FavoriteRecord) -> FavoriteRecord {
    // Each field register has a single total order so the join is commutative, associative, and
    // idempotent.
    fn base_key(r: &FavoriteRecord) -> ((i128, &str, &str), &str, &str, FavoriteKind) {
        (
            stamp_key(&r.added_at, &r.added_by),
            r.machine.as_str(),
            r.path.as_str(),
            r.kind,
        )
    }
    fn label_key(r: &FavoriteRecord) -> ((i128, &str, &str), Option<&str>) {
        (
            stamp_key(&r.label_updated_at, &r.label_updated_on),
            r.label.as_deref(),
        )
    }
    fn pinned_key(r: &FavoriteRecord) -> ((i128, &str, &str), bool) {
        (
            stamp_key(&r.pinned_updated_at, &r.pinned_updated_on),
            r.pinned,
        )
    }
    fn updated_key(r: &FavoriteRecord) -> (i128, &str, &str) {
        stamp_key(&r.updated_at, &r.updated_on)
    }
    let base = if base_key(a) >= base_key(b) { a } else { b };
    let label_src = if label_key(a) >= label_key(b) { a } else { b };
    let pinned_src = if pinned_key(a) >= pinned_key(b) { a } else { b };
    let updated_src = if updated_key(a) >= updated_key(b) {
        a
    } else {
        b
    };

    FavoriteRecord {
        machine: base.machine.clone(),
        path: base.path.clone(),
        kind: base.kind,
        label: label_src.label.clone(),
        pinned: pinned_src.pinned,
        added_at: base.added_at.clone(),
        added_by: base.added_by.clone(),
        updated_at: updated_src.updated_at.clone(),
        updated_on: updated_src.updated_on.clone(),
        label_updated_at: label_src.label_updated_at.clone(),
        label_updated_on: label_src.label_updated_on.clone(),
        pinned_updated_at: pinned_src.pinned_updated_at.clone(),
        pinned_updated_on: pinned_src.pinned_updated_on.clone(),
    }
}

/// Returns the newest timestamp in `file` (in nanoseconds since the Unix epoch), across every live
/// entry and removal tombstone. Used by [`prune_expired_tombstones`] so every node drops expired
/// removals by the exact same document-relative clock rather than its own wall clock.
pub fn newest_document_stamp_nanos(file: &FavoritesFile) -> Option<i128> {
    let mut newest: Option<i128> = None;
    let mut consider = |ts: &str| {
        if let Ok(parsed) = ts.parse::<Timestamp>() {
            let nanos = parsed.as_nanosecond();
            newest = Some(newest.map_or(nanos, |cur| cur.max(nanos)));
        }
    };
    for rec in file.entries.values() {
        consider(&rec.added_at);
        consider(&rec.updated_at);
        consider(&rec.label_updated_at);
        consider(&rec.pinned_updated_at);
    }
    for tomb in file.removed.values() {
        consider(&tomb.removed_at);
    }
    newest
}

/// Removes tombstones whose `removed_at` is strictly older than [`TOMBSTONE_RETENTION_DAYS`] (90
/// days) compared with the newest stamp in `file` (not the local wall clock), so every node
/// holding the same merged document drops the exact same expired tombstones. Returns how many
/// tombstones were pruned.
pub fn prune_expired_tombstones(file: &mut FavoritesFile) -> usize {
    let Some(newest_nanos) = newest_document_stamp_nanos(file) else {
        return 0;
    };
    let retention_secs = TOMBSTONE_RETENTION_DAYS * 24 * 60 * 60;
    let cutoff_nanos = newest_nanos.saturating_sub(i128::from(retention_secs) * 1_000_000_000);
    let before = file.removed.len();
    file.removed.retain(|_, tomb| {
        tomb.removed_at
            .parse::<Timestamp>()
            .is_ok_and(|ts| ts.as_nanosecond() >= cutoff_nanos)
    });
    before - file.removed.len()
}

/// Summary of deterministic pruning performed by [`compact_favorites`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactReport {
    /// Tombstones pruned because they were older than [`TOMBSTONE_RETENTION_DAYS`] relative to the
    /// document's newest stamp.
    pub pruned_expired_tombstones: usize,
    /// Oldest tombstones pruned to stay within [`MAX_RECEIVED_TOMBSTONES`].
    pub pruned_excess_tombstones: usize,
    /// Oldest-added live entries dropped deterministically to fit within [`MAX_FAVORITES_BYTES`].
    pub dropped_live_for_size: usize,
}

fn stamp_nanos(ts: &str) -> i128 {
    ts.parse::<Timestamp>()
        .map(Timestamp::as_nanosecond)
        .unwrap_or(i128::MIN)
}

/// Prunes tombstones older than 90 days relative to the document's newest stamp, then caps
/// remaining tombstones at [`MAX_RECEIVED_TOMBSTONES`] by dropping the oldest tombstones first
/// deterministically (pure function of `file`). Does not drop live entries.
pub fn compact_tombstones(file: &mut FavoritesFile) -> CompactReport {
    let pruned_expired_tombstones = prune_expired_tombstones(file);
    let mut pruned_excess_tombstones = 0usize;
    if file.removed.len() > MAX_RECEIVED_TOMBSTONES {
        let mut order: Vec<(i128, String, String)> = file
            .removed
            .iter()
            .map(|(id, tomb)| {
                (
                    stamp_nanos(&tomb.removed_at),
                    tomb.removed_on.clone(),
                    id.clone(),
                )
            })
            .collect();
        order.sort();
        let excess = file.removed.len() - MAX_RECEIVED_TOMBSTONES;
        for (_, _, id) in order.into_iter().take(excess) {
            if file.removed.remove(&id).is_some() {
                pruned_excess_tombstones += 1;
            }
        }
    }
    CompactReport {
        pruned_expired_tombstones,
        pruned_excess_tombstones,
        dropped_live_for_size: 0,
    }
}

/// Deterministically compacts `file` so it is always valid and fits within [`MAX_FAVORITES_BYTES`]
/// as a pure function of `file` alone (identical on every node):
/// 1. Prunes tombstones strictly older than 90 days relative to the document's newest stamp.
/// 2. Caps tombstones at [`MAX_RECEIVED_TOMBSTONES`] by dropping the oldest tombstones first.
/// 3. If the serialized TOML still exceeds [`MAX_FAVORITES_BYTES`], deterministically drops the
///    oldest-added live entries (`(added_at, added_by, id)` ascending) until it fits.
pub fn compact_favorites(file: &mut FavoritesFile) -> CompactReport {
    let mut report = compact_tombstones(file);
    if file.toml_len_at_most() <= MAX_FAVORITES_BYTES {
        return report;
    }
    let mut len = file.to_toml_string().len();

    if len > MAX_FAVORITES_BYTES {
        let mut order: Vec<(i128, String, String)> = file
            .entries
            .iter()
            .map(|(id, rec)| (stamp_nanos(&rec.added_at), rec.added_by.clone(), id.clone()))
            .collect();
        order.sort();
        for (_, _, id) in order {
            if len <= MAX_FAVORITES_BYTES {
                break;
            }
            if let Some(rec) = file.entries.remove(&id) {
                len -= FavoritesFile {
                    entries: BTreeMap::from([(id, rec)]),
                    ..FavoritesFile::default()
                }
                .tables_toml_len();
                report.dropped_live_for_size += 1;
            }
        }
    }

    // Defensive fallback if tombstones alone somehow exceeded the byte cap.
    while len > MAX_FAVORITES_BYTES {
        let oldest_id = file
            .removed
            .iter()
            .min_by(|(id_a, a), (id_b, b)| {
                (
                    stamp_nanos(&a.removed_at),
                    a.removed_on.as_str(),
                    id_a.as_str(),
                )
                    .cmp(&(
                        stamp_nanos(&b.removed_at),
                        b.removed_on.as_str(),
                        id_b.as_str(),
                    ))
            })
            .map(|(id, _)| id.clone());
        let Some((id, tomb)) = oldest_id.and_then(|id| file.removed.remove_entry(&id)) else {
            break;
        };
        len -= FavoritesFile {
            removed: BTreeMap::from([(id, tomb)]),
            ..FavoritesFile::default()
        }
        .tables_toml_len();
        report.pruned_excess_tombstones += 1;
    }

    debug_assert_eq!(len, file.to_toml_string().len());
    report
}

fn truncation_notice_path(paths: &Paths) -> PathBuf {
    paths
        .state_dir()
        .join("sync")
        .join("favorites-truncated.json")
}

/// Records that `dropped_live` oldest-added live entries were dropped to keep `favorites.toml`
/// within [`MAX_FAVORITES_BYTES`], so `fav.list` can inform the user.
pub fn record_truncation_notice(paths: &Paths, dropped_live: usize) {
    if dropped_live == 0 {
        return;
    }
    let path = truncation_notice_path(paths);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = json!({ "dropped_live": dropped_live }).to_string();
    let _ = write_atomically(&path, payload.as_bytes());
}

fn read_truncation_notice(paths: &Paths) -> usize {
    let path = truncation_notice_path(paths);
    legion_core::config::read_regular_file(&path)
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|val| val.get("dropped_live").and_then(Value::as_u64))
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
}

fn clear_truncation_notice(paths: &Paths) {
    let _ = std::fs::remove_file(truncation_notice_path(paths));
}

fn format_truncation_notice(dropped: usize) -> String {
    let noun = if dropped == 1 {
        "oldest-added favourite was"
    } else {
        "oldest-added favourites were"
    };
    format!(
        "favorites.toml reached its 4 MiB size limit, so the {dropped} {noun} dropped to fit. Remove unused favourites to free space."
    )
}

/// Outcome of atomically merging and saving `favorites.toml`.
#[derive(Clone, Debug)]
pub struct FavoritesMergeOutcome {
    /// Bytes on disk before the merge, or `None` if `favorites.toml` did not exist.
    pub bytes_before: Option<Vec<u8>>,
    /// Canonical TOML written to `favorites.toml`.
    pub canonical_toml: String,
    /// Merged document after compaction.
    pub favorites: FavoritesFile,
    /// Backup path under `<state_dir>/sync/backups/favorites.toml.bak`, if a previous file existed.
    pub backup: Option<String>,
    /// Warnings about received entries or tombstones skipped or dropped for size.
    pub warnings: Vec<String>,
}

/// Acquires `<state_dir>/sync/favorites.lock`, checks `check_precondition`, merges `incoming` into
/// local `favorites.toml`, skips individual entries stamped more than 24 hours in the future,
/// compacts tombstones and enforces [`MAX_FAVORITES_BYTES`] deterministically, backs up any
/// previous file, and writes the merged file atomically.
pub fn apply_favorites_merge_blocking<F>(
    paths: &Paths,
    incoming: &FavoritesFile,
    check_precondition: F,
) -> Result<FavoritesMergeOutcome, ErrorBody>
where
    F: FnOnce(Option<&[u8]>) -> Result<(), ErrorBody>,
{
    let lock_path = favorites_lock_path(paths);
    let _held = acquire_favorites_lock(&lock_path)?;

    let target = paths.config_file(FavoritesFile::FILE);
    let bytes_before = read_optional_bytes(&target)?;
    check_precondition(bytes_before.as_deref())?;

    let local = match bytes_before.as_deref() {
        Some(bytes) => parse_favorites_bytes_lenient(&target, bytes)?,
        None => FavoritesFile::default(),
    };
    let now = Timestamp::now();
    let (sanitized_incoming, mut warnings) = sanitize_received_favorites(incoming, now);
    let mut merged = merge_favorites(&local, &sanitized_incoming);
    let compact = compact_favorites(&mut merged);
    if compact.dropped_live_for_size > 0 {
        record_truncation_notice(paths, compact.dropped_live_for_size);
        warnings.push(format_truncation_notice(compact.dropped_live_for_size));
    }
    merged.validate().map_err(|reason| {
        ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("Merged favorites.toml is invalid: {reason}."),
        )
    })?;
    let canonical_toml = merged.to_toml_string();

    let backup = write_backup_if_present(paths, bytes_before.as_deref())?;
    write_favorites_atomically(&target, &canonical_toml)?;

    let removed_ids: Vec<String> = merged.removed.keys().cloned().collect();
    if !removed_ids.is_empty() {
        crate::fav_identity::remove_entries_blocking(paths, &removed_ids);
    }

    Ok(FavoritesMergeOutcome {
        bytes_before,
        canonical_toml,
        favorites: merged,
        backup,
        warnings,
    })
}

fn favorites_lock_path(paths: &Paths) -> PathBuf {
    paths.state_dir().join("sync").join("favorites.lock")
}

fn acquire_favorites_lock(lock_path: &Path) -> Result<FileLock, ErrorBody> {
    acquire_favorites_lock_timeout(lock_path, LOCK_TIMEOUT)
}

fn acquire_favorites_lock_timeout(
    lock_path: &Path,
    timeout: Duration,
) -> Result<FileLock, ErrorBody> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be created: {err}.", parent.display()),
            )
        })?;
    }
    FileLock::acquire_timeout(lock_path, LockMode::Exclusive, timeout).map_err(|err| match err {
        OsError::TimedOut { .. } => ErrorBody::new(
            ErrorCode::Busy,
            "Another call has been updating favorites.toml for too long.",
        )
        .with_hint("Try again in a moment."),
        other => ErrorBody::new(
            ErrorCode::Failed,
            format!("{} cannot be locked: {other}.", lock_path.display()),
        ),
    })
}

/// A filesystem path mutation performed on this node that may require rewriting or tombstoning
/// local favourites.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathChange {
    /// An entry (file, symbolic link, or directory) moved or renamed from `from` to `to`.
    Moved {
        /// Previous absolute or `~`-prefixed path on this node.
        from: String,
        /// New absolute or `~`-prefixed path on this node.
        to: String,
        /// Whether the moved entry is a directory (also rewrites nested favourites under `from`).
        is_dir: bool,
    },
    /// An entry (file, symbolic link, or directory) was permanently removed.
    Removed {
        /// Removed absolute or `~`-prefixed path on this node.
        path: String,
        /// Whether the removed entry was a directory (also removes nested favourites under `path`).
        is_dir: bool,
    },
}

/// Outcome summary returned by [`apply_path_change_blocking`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathChangeReport {
    /// Number of live favourites rewritten to a new path (or merged onto an existing target).
    pub moved: usize,
    /// Number of live favourites removed (tombstoned).
    pub removed: usize,
    /// Pairs of `(old_id, new_id)` for rewritten entries.
    pub rewritten_ids: Vec<(String, String)>,
    /// Favourite ids that were removed (tombstoned).
    pub removed_ids: Vec<String>,
}

impl PathChangeReport {
    /// Total number of favourites modified (`moved + removed`).
    pub fn total_changed(&self) -> usize {
        self.moved + self.removed
    }
}

fn advance_stamp_past_record(
    mut stamp_ts: Timestamp,
    rec: &FavoriteRecord,
    floor: Timestamp,
) -> Timestamp {
    stamp_ts = effective_stamp(stamp_ts, Some(&rec.added_at), floor);
    stamp_ts = effective_stamp(stamp_ts, Some(&rec.updated_at), floor);
    stamp_ts = effective_stamp(stamp_ts, Some(&rec.label_updated_at), floor);
    effective_stamp(stamp_ts, Some(&rec.pinned_updated_at), floor)
}

/// Rewrites one live favourite `old_id` to `(new_machine, new_path)` in `file` using the CRDT
/// incarnation rules shared by machine-rename migration and path-change rewrites.
///
/// - When `old_id == new_id` (for example a case-only rename on Windows where normalized ids
///   match), updates the record in place with a fresh incarnation stamp without adding a tombstone.
/// - When `new_id` already holds a live record (move with overwrite), tombstones `old_id` and
///   merges into the existing `new_id` record: `pinned` is true if either was pinned, and the
///   existing label is kept unless empty.
/// - Otherwise tombstones `old_id` and writes a new live incarnation at `new_id`, carrying over
///   `kind`, `label`, `pinned`, and `added_by`, with stamps strictly newer than the old record and
///   any previous tombstone at `new_id`.
///
/// Returns `Some((new_id, updated_record))` when `old_id` was live in `file`.
pub fn rewrite_favorite_incarnation(
    file: &mut FavoritesFile,
    old_id: &str,
    new_machine: &str,
    new_path: String,
    writer_node: &str,
    now: Timestamp,
    floor: Timestamp,
) -> Option<(String, FavoriteRecord)> {
    let old_rec = file.entries.remove(old_id)?;
    let new_id = favorite_id(new_machine, &new_path);

    let prev_tomb = file.removed.remove(&new_id);
    let mut stamp_ts = advance_stamp_past_record(now, &old_rec, floor);
    if let Some(ref tomb) = prev_tomb {
        stamp_ts = effective_stamp(stamp_ts, Some(&tomb.removed_at), floor);
    }

    if old_id == new_id {
        let stamp = format_timestamp(stamp_ts);
        let updated = FavoriteRecord {
            machine: new_machine.to_owned(),
            path: new_path,
            kind: old_rec.kind,
            label: old_rec.label,
            pinned: old_rec.pinned,
            added_at: stamp.clone(),
            added_by: old_rec.added_by,
            updated_at: stamp.clone(),
            updated_on: writer_node.to_owned(),
            label_updated_at: stamp.clone(),
            label_updated_on: writer_node.to_owned(),
            pinned_updated_at: stamp,
            pinned_updated_on: writer_node.to_owned(),
        };
        file.entries.insert(new_id.clone(), updated.clone());
        return Some((new_id, updated));
    }

    if let Some(existing) = file.entries.get_mut(&new_id) {
        stamp_ts = advance_stamp_past_record(stamp_ts, existing, floor);
        let stamp = format_timestamp(stamp_ts);

        file.removed.insert(
            old_id.to_owned(),
            FavoriteTombstone {
                removed_at: stamp.clone(),
                removed_on: writer_node.to_owned(),
            },
        );

        let path_changed = existing.path != new_path;
        existing.path = new_path;
        if path_changed {
            // Advance the incarnation stamp so case-only path changes at an existing Windows id
            // also win deterministically across merges.
            existing.added_at = stamp.clone();
            existing.label_updated_at = stamp.clone();
            existing.label_updated_on = writer_node.to_owned();
            existing.pinned_updated_at = stamp.clone();
            existing.pinned_updated_on = writer_node.to_owned();
        }
        let merged_pinned = existing.pinned || old_rec.pinned;
        if merged_pinned != existing.pinned {
            existing.pinned = merged_pinned;
            existing.pinned_updated_at = stamp.clone();
            existing.pinned_updated_on = writer_node.to_owned();
        }
        let has_existing_label = existing
            .label
            .as_deref()
            .is_some_and(|label| !label.trim().is_empty());
        if !has_existing_label
            && let Some(old_label) = old_rec.label
            && !old_label.trim().is_empty()
        {
            existing.label = Some(old_label);
            existing.label_updated_at = stamp.clone();
            existing.label_updated_on = writer_node.to_owned();
        }
        existing.updated_at = stamp;
        existing.updated_on = writer_node.to_owned();
        return Some((new_id, existing.clone()));
    }

    let stamp = format_timestamp(stamp_ts);
    file.removed.insert(
        old_id.to_owned(),
        FavoriteTombstone {
            removed_at: stamp.clone(),
            removed_on: writer_node.to_owned(),
        },
    );
    // Preserve original `added_at` so renamed pinned items keep their position in the strip.
    // Only re-stamp `added_at` when a tombstone at `new_id` is newer than or equal to the
    // original `added_at` (otherwise the tombstone would beat the live record on merge).
    let needs_fresh_added_at = prev_tomb.as_ref().is_some_and(|tomb| {
        let old_nanos = old_rec
            .added_at
            .parse::<Timestamp>()
            .map(|t| t.as_nanosecond())
            .unwrap_or(i128::MIN);
        let tomb_nanos = tomb
            .removed_at
            .parse::<Timestamp>()
            .map(|t| t.as_nanosecond())
            .unwrap_or(i128::MAX);
        tomb_nanos >= old_nanos
    });
    let added_at = if needs_fresh_added_at {
        stamp.clone()
    } else {
        old_rec.added_at
    };
    let migrated = FavoriteRecord {
        machine: new_machine.to_owned(),
        path: new_path,
        kind: old_rec.kind,
        label: old_rec.label,
        pinned: old_rec.pinned,
        added_at,
        added_by: old_rec.added_by,
        updated_at: stamp.clone(),
        updated_on: writer_node.to_owned(),
        label_updated_at: stamp.clone(),
        label_updated_on: writer_node.to_owned(),
        pinned_updated_at: stamp,
        pinned_updated_on: writer_node.to_owned(),
    };
    file.entries.insert(new_id.clone(), migrated.clone());
    Some((new_id, migrated))
}

#[cfg(test)]
thread_local! {
    #[allow(clippy::type_complexity)]
    static PATH_CHANGE_BEFORE_WRITE_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&Path)>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn run_path_change_before_write_hook(lock_path: &Path) {
    PATH_CHANGE_BEFORE_WRITE_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(lock_path);
        }
    });
}

/// Rewrites or tombstones local favourites on `node` affected by `change`, under
/// `<state_dir>/sync/favorites.lock`, writing `favorites.toml` atomically when anything changed.
///
/// Only entries whose `machine == node` are considered. Callers that want fleet propagation should
/// call [`push_favorites_to_fleet`] when [`PathChangeReport::total_changed`] is non-zero.
pub fn apply_path_change_blocking(
    paths: &Paths,
    node: &str,
    change: PathChange,
) -> Result<PathChangeReport, ErrorBody> {
    apply_path_change_with_aliases_blocking(paths, node, change, None)
}

/// Like [`apply_path_change_blocking`], also considering an optional caller-supplied raw path
/// alias (for example a path through a symlinked parent folder or a Windows 8.3 short path before
/// canonicalisation) so favourites stored in either form are rewritten cleanly.
pub fn apply_path_change_with_aliases_blocking(
    paths: &Paths,
    node: &str,
    change: PathChange,
    raw_alias: Option<PathChange>,
) -> Result<PathChangeReport, ErrorBody> {
    apply_path_change_blocking_with_timeout(
        paths,
        node,
        change,
        raw_alias,
        PATH_CHANGE_LOCK_TIMEOUT,
    )
}

fn is_lexically_clean_favorite_path(path: &str) -> bool {
    if validate_path_for_os(path, None).is_err() {
        return false;
    }
    if path == "~" {
        return true;
    }
    let rest = if let Some(r) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        r
    } else if is_windows_unc_path(path) {
        &path[2..]
    } else if is_windows_drive_path(path) {
        path[2..].strip_prefix(['/', '\\']).unwrap_or(&path[2..])
    } else if let Some(r) = path.strip_prefix('/') {
        r
    } else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    if rest.ends_with(['/', '\\']) {
        return false;
    }
    rest.split(['/', '\\'])
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn apply_path_change_blocking_with_timeout(
    paths: &Paths,
    node: &str,
    change: PathChange,
    raw_alias: Option<PathChange>,
    lock_timeout: Duration,
) -> Result<PathChangeReport, ErrorBody> {
    let target = paths.config_file(FavoritesFile::FILE);
    let Some(preview_bytes) = read_optional_bytes(&target)? else {
        return Ok(PathChangeReport::default());
    };
    let home = paths.home().and_then(|p| p.to_str());

    // Pre-compute canonical target paths and per-entry canonical paths outside `favorites.lock`
    // using the sidecar's recorded `canonical_path` as a candidate filter, so holding the lock
    // never performs disk I/O on other favourites' filesystems (such as a hung network mount).
    let (fold_case, is_dir_target, canon_from, canon_to) = match &change {
        PathChange::Moved { from, to, is_dir } => (
            volume_case_insensitive(from, home),
            *is_dir,
            canonicalize_existing_ancestor(&expand_tilde_with_home(from, home))
                .unwrap_or_else(|| expand_tilde_with_home(from, home)),
            canonicalize_existing_ancestor(&expand_tilde_with_home(to, home))
                .unwrap_or_else(|| expand_tilde_with_home(to, home)),
        ),
        PathChange::Removed { path, is_dir } => (
            volume_case_insensitive(path, home),
            *is_dir,
            canonicalize_existing_ancestor(&expand_tilde_with_home(path, home))
                .unwrap_or_else(|| expand_tilde_with_home(path, home)),
            String::new(),
        ),
    };
    let sidecar = crate::fav_identity::load_sidecar(paths);
    let mut cached_canon: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    if let Ok(preview_file) = parse_favorites_bytes_lenient(&target, &preview_bytes) {
        // The 50 ms pre-lock bound is checked between uncached entries (so a single hung hard
        // mount on an uncached favourite can still block this call outside `favorites.lock`, and
        // any uncached alias stars past the deadline are left for the background follower).
        let pre_deadline = std::time::Instant::now() + Duration::from_millis(50);
        for (id, rec) in &preview_file.entries {
            if rec.machine != node {
                continue;
            }
            if let Some(cached_cp) = sidecar
                .entries
                .get(id)
                .and_then(|entry| entry.canonical_path.as_deref())
            {
                // Normalize the cached path the same way as `from` (strip `\\?\`, case-fold on
                // case-insensitive volumes) and treat a cache hit as a candidate only: re-resolve
                // the stored path before the lock so a retargeted symlink cannot match a stale
                // cache entry. Entries that do not match `from` never touch the filesystem.
                let cp_clean = strip_windows_verbatim_prefix_str(cached_cp);
                if !path_matches_target_with_case(
                    cp_clean.as_ref(),
                    &canon_from,
                    is_dir_target,
                    home,
                    fold_case,
                ) {
                    continue;
                }
                let expanded = expand_tilde_with_home(&rec.path, home);
                if let Some(fresh) = canonicalize_existing_ancestor(&expanded)
                    && normalize_path_for_match(&fresh, fold_case)
                        == normalize_path_for_match(cp_clean.as_ref(), fold_case)
                {
                    cached_canon.insert(id.clone(), fresh);
                }
                continue;
            }
            if sidecar
                .entries
                .get(id)
                .is_some_and(|s| s.gone.as_deref() == Some("volume"))
            {
                continue;
            }
            if std::time::Instant::now() >= pre_deadline {
                break;
            }
            let expanded = expand_tilde_with_home(&rec.path, home);
            if let Some(canon_rec) = canonicalize_existing_ancestor(&expanded) {
                cached_canon.insert(id.clone(), canon_rec);
            }
        }
    }

    let lock_path = favorites_lock_path(paths);
    let _held = acquire_favorites_lock_timeout(&lock_path, lock_timeout)?;

    let Some(bytes_before) = read_optional_bytes(&target)? else {
        return Ok(PathChangeReport::default());
    };
    let mut file = parse_favorites_bytes_lenient(&target, &bytes_before)?;
    let now = Timestamp::now();
    let floor = build_time_floor();
    let mut report = PathChangeReport::default();

    match change {
        PathChange::Moved { from, to, is_dir } => {
            let raw_pair = match raw_alias {
                Some(PathChange::Moved {
                    from: rf, to: rt, ..
                }) => Some((rf, rt)),
                _ => None,
            };
            let mut matched: Vec<(String, String, bool)> = file
                .entries
                .iter()
                .filter(|(_, rec)| rec.machine == node)
                .filter_map(|(id, rec)| {
                    // 1. Prefer the caller's raw form so symlinked folders and Windows 8.3 paths
                    //    keep the stored path spelling the user expects, but only when the
                    //    rewritten path is valid and lexically clean (no `.`, `..`, or `//`).
                    let rewritten = raw_pair
                        .as_ref()
                        .and_then(|(rf, rt)| {
                            rewrite_path_for_move_with_case(
                                &rec.path, rf, rt, is_dir, home, fold_case,
                            )
                        })
                        .filter(|(new_p, _)| is_lexically_clean_favorite_path(new_p))
                        // 2. Match the canonical path directly.
                        .or_else(|| {
                            rewrite_path_for_move_with_case(
                                &rec.path, &from, &to, is_dir, home, fold_case,
                            )
                        })
                        // 3. Compare both sides in one canonical form using the pre-resolved
                        //    canonical path (sidecar cache or pre-lock lookup), case-folded only
                        //    when the volume is case-insensitive.
                        .or_else(|| {
                            let canon_rec = cached_canon.get(id)?;
                            let (mut new_p, is_exact) = rewrite_path_for_move_with_case(
                                canon_rec,
                                &canon_from,
                                &canon_to,
                                is_dir,
                                home,
                                fold_case,
                            )?;
                            if rec.path == "~"
                                || rec.path.starts_with("~/")
                                || rec.path.starts_with("~\\")
                            {
                                new_p = prefer_tilde_base(&rec.path, &new_p, home);
                            }
                            Some((new_p, is_exact))
                        })?;
                    let (new_path, is_exact) = rewritten;
                    if new_path == rec.path {
                        return None;
                    }
                    Some((id.clone(), new_path, is_exact))
                })
                .collect();
            if matched.is_empty() {
                return Ok(report);
            }
            matched.sort();
            for (old_id, new_path, is_exact) in matched {
                if is_exact
                    && let Some(rec) = file.entries.get_mut(&old_id)
                    && rec
                        .label
                        .as_deref()
                        .is_some_and(|label| label_matches_old_name(label, &rec.path, home))
                {
                    rec.label = None;
                }
                if let Some((new_id, _)) = rewrite_favorite_incarnation(
                    &mut file, &old_id, node, new_path, node, now, floor,
                ) {
                    report.moved += 1;
                    report.rewritten_ids.push((old_id, new_id));
                }
            }
        }
        PathChange::Removed { path, is_dir } => {
            let canon_target = canon_from;
            let raw_path = match raw_alias {
                Some(PathChange::Removed { path: rp, .. }) => Some(rp),
                _ => None,
            };
            let mut matched: Vec<String> = file
                .entries
                .iter()
                .filter(|(_, rec)| rec.machine == node)
                .filter(|(id, rec)| {
                    if raw_path.as_deref().is_some_and(|rp| {
                        path_matches_target_with_case(&rec.path, rp, is_dir, home, fold_case)
                    }) {
                        return true;
                    }
                    if path_matches_target_with_case(&rec.path, &path, is_dir, home, fold_case) {
                        return true;
                    }
                    cached_canon.get(*id).is_some_and(|canon_rec| {
                        path_matches_target_with_case(
                            canon_rec,
                            &canon_target,
                            is_dir,
                            home,
                            fold_case,
                        )
                    })
                })
                .map(|(id, _)| id.clone())
                .collect();
            if matched.is_empty() {
                return Ok(report);
            }
            matched.sort();
            for old_id in matched {
                let Some(old_rec) = file.entries.remove(&old_id) else {
                    continue;
                };
                let stamp_ts = advance_stamp_past_record(now, &old_rec, floor);
                let stamp = format_timestamp(stamp_ts);
                file.removed.insert(
                    old_id.clone(),
                    FavoriteTombstone {
                        removed_at: stamp,
                        removed_on: node.to_owned(),
                    },
                );
                report.removed += 1;
                report.removed_ids.push(old_id);
            }
        }
    }

    if report.total_changed() == 0 {
        return Ok(report);
    }

    let compact = compact_favorites(&mut file);
    if compact.dropped_live_for_size > 0 {
        record_truncation_notice(paths, compact.dropped_live_for_size);
    } else if file.entries.len() < MAX_LOCAL_LIVE_FAVORITES {
        clear_truncation_notice(paths);
    }
    file.validate().map_err(|reason| {
        ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("favorites.toml validation failed: {reason}."),
        )
    })?;
    let canonical = file.to_toml_string();
    crate::fav_identity::announce_rewritten_ids_blocking(paths, &report.rewritten_ids, &file, node);
    #[cfg(test)]
    run_path_change_before_write_hook(&lock_path);
    write_backup_if_present(paths, Some(&bytes_before))?;
    write_favorites_atomically(&target, &canonical)?;
    if !report.rewritten_ids.is_empty() {
        crate::fav_identity::apply_rewritten_ids_blocking(
            paths,
            &report.rewritten_ids,
            &file,
            node,
        );
    }
    if !report.removed_ids.is_empty() {
        crate::fav_identity::remove_entries_blocking(paths, &report.removed_ids);
    }
    Ok(report)
}

fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>, ErrorBody> {
    legion_core::config::read_regular_file(path)
}

fn write_backup_if_present(
    paths: &Paths,
    bytes_before: Option<&[u8]>,
) -> Result<Option<String>, ErrorBody> {
    let Some(old_bytes) = bytes_before else {
        return Ok(None);
    };
    let backup_path = paths
        .state_dir()
        .join("sync")
        .join("backups")
        .join("favorites.toml.bak");
    if let Some(parent) = backup_path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be created: {err}.", parent.display()),
            )
        })?;
    }
    write_atomically(&backup_path, old_bytes).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Backup {} cannot be written: {err}.", backup_path.display()),
        )
    })?;
    Ok(Some(backup_path.display().to_string()))
}

fn write_favorites_atomically(target: &Path, canonical_toml: &str) -> Result<(), ErrorBody> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be created: {err}.", parent.display()),
            )
        })?;
    }
    write_atomically(target, canonical_toml.as_bytes()).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} cannot be written: {err}.", target.display()),
        )
    })
}

fn parse_favorites_bytes_lenient(path: &Path, bytes: &[u8]) -> Result<FavoritesFile, ErrorBody> {
    if bytes.len() > MAX_LOCAL_DISK_FAVORITES_BYTES {
        return Err(favorites_size_limit_error(bytes.len()));
    }
    parse::<FavoritesFile>(path, bytes)
}

fn load_favorites(paths: &Paths) -> Result<FavoritesFile, ErrorBody> {
    let (file, _) = load_favorites_compacted(paths)?;
    Ok(file)
}

pub(crate) fn load_favorites_snapshot(paths: &Paths) -> Result<FavoritesFile, ErrorBody> {
    load_favorites(paths)
}

pub(crate) fn expand_tilde_for_host(path: &str, home: Option<&Path>) -> PathBuf {
    let home_str = home.and_then(|p| p.to_str());
    PathBuf::from(expand_tilde_with_home(path, home_str))
}

#[cfg(test)]
pub(crate) fn write_favorites_for_test(paths: &Paths, file: &FavoritesFile) {
    let target = paths.config_file(FavoritesFile::FILE);
    let _ = write_favorites_atomically(&target, &file.to_toml_string());
}

fn load_favorites_compacted(paths: &Paths) -> Result<(FavoritesFile, CompactReport), ErrorBody> {
    let target = paths.config_file(FavoritesFile::FILE);
    let mut file = match read_optional_bytes(&target)? {
        Some(bytes) => parse_favorites_bytes_lenient(&target, &bytes)?,
        None => FavoritesFile::default(),
    };
    let report = compact_favorites(&mut file);
    Ok((file, report))
}

/// Entry view returned by `fav.list`, `fav.add`, and `fav.set`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteView {
    /// Stable favourite identifier.
    pub id: String,
    /// Machine holding this path.
    pub machine: String,
    /// Path on `machine`.
    pub path: String,
    /// `file` or `dir`.
    pub kind: FavoriteKind,
    /// Extension-based category for files (`image`, `video`, `audio`, `document`, `text`,
    /// `archive`, `other`); omitted for directories.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<&'static str>,
    /// Optional human-readable label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Whether pinned to the top of Files.
    pub pinned: bool,
    /// RFC 3339 UTC timestamp when added.
    pub added_at: String,
    /// Principal that added the favourite.
    pub added_by: String,
    /// Whether the path currently exists on disk, reported cheaply when `machine` is this node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exists: Option<bool>,
    /// Missing reason (`"bin"`, `"volume"`, or `"missing"`), reported only for entries on this
    /// node when `exists` is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gone: Option<String>,
    /// Optional human-readable note (for example when an existing entry's stored path is not valid
    /// on the operating system currently running this node).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Maps a file path's extension (case-insensitive) to its category per `docs/legion/files.md`.
pub fn category_for_path(path: &str) -> &'static str {
    let file_name = path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    let ext = file_name
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let Some(ext) = ext else {
        return "other";
    };
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "heic" | "heif" | "bmp" | "svg"
        | "tif" | "tiff" | "ico" | "jxl" => "image",
        "mp4" | "m4v" | "mov" | "webm" | "mkv" | "avi" | "wmv" | "flv" | "m2ts" | "3gp" | "ogv"
        | "mpg" | "mpeg" => "video",
        "mp3" | "m4a" | "aac" | "flac" | "ogg" | "opus" | "wav" | "wma" | "aiff" | "aif"
        | "mid" | "midi" => "audio",
        "pdf" | "epub" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods"
        | "odp" | "rtf" | "pages" | "numbers" | "key" => "document",
        "txt" | "md" | "markdown" | "log" | "csv" | "tsv" | "json" | "jsonl" | "toml" | "yaml"
        | "yml" | "xml" | "html" | "htm" | "css" | "scss" | "less" | "js" | "mjs" | "cjs"
        | "ts" | "tsx" | "jsx" | "rs" | "py" | "go" | "c" | "h" | "cpp" | "hpp" | "cc" | "hh"
        | "java" | "kt" | "swift" | "rb" | "php" | "sh" | "bash" | "zsh" | "fish" | "ps1"
        | "sql" | "ini" | "cfg" | "conf" | "env" | "diff" | "patch" | "tex" | "rst" | "org"
        | "nix" | "lua" | "zig" | "r" | "dart" | "ex" | "exs" | "erl" | "hs" | "ml" | "scala"
        | "groovy" | "gradle" | "cmake" => "text",
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "zstd" | "7z" | "rar" | "lz4"
        | "cab" | "iso" | "dmg" | "deb" | "rpm" | "apk" => "archive",
        _ => "other",
    }
}

fn view_of(
    id: &str,
    record: &FavoriteRecord,
    here: &str,
    local_checked: Option<&Path>,
    sidecar_gone: Option<&str>,
    note: Option<String>,
) -> FavoriteView {
    let (exists, gone) = if record.machine == here {
        match local_checked {
            Some(p) => match std::fs::metadata(p) {
                Ok(meta) => {
                    let kind_ok = match record.kind {
                        FavoriteKind::Dir => meta.is_dir(),
                        FavoriteKind::File => !meta.is_dir(),
                    };
                    if kind_ok {
                        (Some(true), None)
                    } else {
                        (
                            Some(false),
                            Some(sidecar_gone.unwrap_or("missing").to_owned()),
                        )
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => (None, None),
                Err(_) => (
                    Some(false),
                    Some(sidecar_gone.unwrap_or("missing").to_owned()),
                ),
            },
            None => (None, None),
        }
    } else {
        (None, None)
    };
    FavoriteView {
        id: id.to_owned(),
        machine: record.machine.clone(),
        path: record.path.clone(),
        kind: record.kind,
        category: (record.kind == FavoriteKind::File).then(|| category_for_path(&record.path)),
        label: record.label.clone(),
        pinned: record.pinned,
        added_at: record.added_at.clone(),
        added_by: record.added_by.clone(),
        exists,
        gone,
        note,
    }
}

/// Operating system family of a machine for cross-platform path validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetOs {
    /// Linux, macOS, and other Unix-like systems.
    Unix,
    /// Windows (drive letters and UNC paths).
    Windows,
}

impl TargetOs {
    /// Operating system family of the host running this binary.
    pub const HOST: TargetOs = if cfg!(windows) {
        TargetOs::Windows
    } else {
        TargetOs::Unix
    };
}

/// Looks up the operating system family of fleet machine `machine` from `fleet.toml` (explicit
/// `os` field or systems' `os` fields) and, failing that, `<state_dir>/fleet-cache.json`.
/// Returns `None` when the machine's OS is not known locally.
fn fleet_machine_os(paths: &Paths, machine: &str) -> Option<TargetOs> {
    let parse_os = |s: &str| match s.to_ascii_lowercase().as_str() {
        "unix" | "linux" | "macos" | "darwin" => Some(TargetOs::Unix),
        "windows" | "win" => Some(TargetOs::Windows),
        _ => None,
    };

    if let Ok(Some(bytes)) =
        legion_core::config::read_regular_file(&paths.config_file("fleet.toml"))
        && let Ok(text) = std::str::from_utf8(&bytes)
        && let Ok(doc) = text.parse::<DocumentMut>()
        && let Some(entry) = doc
            .get("machines")
            .and_then(Item::as_table_like)
            .and_then(|m| m.get(machine))
            .and_then(Item::as_table_like)
    {
        if let Some(os) = entry.get("os").and_then(Item::as_str).and_then(parse_os) {
            return Some(os);
        }
        if let Some(systems) = entry.get("systems").and_then(Item::as_array_of_tables) {
            let mut seen: Option<TargetOs> = None;
            let mut mixed = false;
            for sys in systems.iter() {
                if let Some(os) = sys.get("os").and_then(Item::as_str).and_then(parse_os) {
                    match seen {
                        None => seen = Some(os),
                        Some(prev) if prev == os => {}
                        Some(_) => mixed = true,
                    }
                }
            }
            if !mixed && let Some(os) = seen {
                return Some(os);
            }
        }
    }

    if let Ok(Some(bytes)) =
        legion_core::config::read_regular_file(&paths.state_dir().join("fleet-cache.json"))
        && let Ok(cache) = serde_json::from_slice::<Value>(&bytes)
    {
        let last_sys = cache
            .get("last_system")
            .and_then(Value::as_object)
            .and_then(|m| m.get(machine))
            .and_then(Value::as_str);
        if let Some(last_os) = cache.get("last_os").and_then(Value::as_object) {
            if let Some(sys) = last_sys
                && let Some(os) = last_os
                    .get(&format!("{machine}::{sys}"))
                    .and_then(Value::as_str)
                    .and_then(parse_os)
            {
                return Some(os);
            }
            if let Some(os) = last_os
                .get(machine)
                .and_then(Value::as_str)
                .and_then(parse_os)
            {
                return Some(os);
            }
        }
    }

    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EntryVisibility {
    local_checked: Option<PathBuf>,
    note: Option<String>,
}

/// Checks whether a favourite entry is visible to `ctx.grant()`, returning its checked local path
/// and any note when `record.machine == ctx.node_name()`.
///
/// An entry that already exists in `favorites.toml` is NEVER hidden or dropped merely because its
/// stored path is not valid for the node's current OS (for example a Unix `/srv/...` path read on
/// Windows or a dual-boot machine booted into its other OS): unconfined callers always see and can
/// remove it with a note, and path-confined callers see it when it syntactically matches their
/// configured `paths`.
fn check_visibility(ctx: &Ctx, record: &FavoriteRecord) -> Option<EntryVisibility> {
    check_visibility_for_os(
        ctx.paths(),
        ctx.node_name(),
        ctx.grant(),
        record,
        TargetOs::HOST,
    )
}

fn check_visibility_for_os(
    paths: &Paths,
    node_name: &str,
    grant: &legion_core::Grant,
    record: &FavoriteRecord,
    host_os: TargetOs,
) -> Option<EntryVisibility> {
    let invalid_os_note = "Path is not valid on this operating system.".to_owned();
    if record.machine == node_name {
        let valid_for_host = validate_path_for_os(&record.path, Some(host_os)).is_ok();
        if valid_for_host && host_os == TargetOs::HOST {
            match grant.check_path(&record.path, Access::Read) {
                Ok(checked) => {
                    return Some(EntryVisibility {
                        local_checked: Some(checked),
                        note: None,
                    });
                }
                Err(err) if err.code == ErrorCode::Denied => {
                    // Hide local entries denied by secret-location, own-dir, or root rules,
                    // regardless of whether the role configures `paths`. Only fall through for
                    // a confined role whose favourite's parent directory is missing when its
                    // nearest existing ancestor is allowed.
                    let expanded = expand_tilde_for_host(&record.path, paths.home());
                    let parent_missing = expanded.parent().is_some_and(|p| !p.exists());
                    if !parent_missing || grant.roots().is_none() {
                        return None;
                    }
                    let mut anc = expanded.parent();
                    while let Some(dir) = anc {
                        if dir.exists() {
                            if grant.check_path(dir, Access::Read).is_err() {
                                return None;
                            }
                            break;
                        }
                        anc = dir.parent();
                    }
                }
                Err(_) => {}
            }
        }
        if let Some(roots) = grant.roots() {
            let root_strs: Vec<&str> = roots.iter().map(|r| r.as_str()).collect();
            let os_hint = valid_for_host.then_some(host_os);
            if remote_path_within_roots(&record.path, &root_strs, os_hint) {
                Some(EntryVisibility {
                    local_checked: None,
                    note: (!valid_for_host).then_some(invalid_os_note),
                })
            } else {
                None
            }
        } else {
            Some(EntryVisibility {
                local_checked: None,
                note: (!valid_for_host).then_some(invalid_os_note),
            })
        }
    } else if let Some(roots) = grant.roots() {
        let peer_os = fleet_machine_os(paths, &record.machine);
        let root_strs: Vec<&str> = roots.iter().map(|r| r.as_str()).collect();
        if remote_path_within_roots(&record.path, &root_strs, peer_os) {
            Some(EntryVisibility {
                local_checked: None,
                note: None,
            })
        } else {
            None
        }
    } else {
        Some(EntryVisibility {
            local_checked: None,
            note: None,
        })
    }
}

/// Arguments of `fav.list`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    /// Keep only entries on this fleet machine.
    #[serde(default)]
    machine: Option<String>,
    /// When set, keep only pinned (`true`) or unpinned (`false`) entries.
    #[serde(default)]
    pinned: Option<bool>,
}

/// Result of `fav.list`.
#[derive(Debug, Serialize)]
struct ListResult {
    entries: Vec<FavoriteView>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated_by_size: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    notice: Option<String>,
}

async fn list(ctx: &Ctx, args: ListArgs) -> Result<ListResult, ToolError> {
    if let Some(ref machine) = args.machine {
        validate_machine_name(machine).map_err(|reason| {
            ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("fav.list: `machine` {machine:?} is not valid: {reason}."),
            )
        })?;
    }
    let paths = ctx.paths().clone();
    let here = ctx.node_name().to_owned();
    let (mut favorites, mut dropped, mut sidecar, has_newly_missing_local) =
        blocking("fav.list", {
            let paths = paths.clone();
            let here = here.clone();
            move || {
                let (file, report) = load_favorites_compacted(&paths)?;
                let dropped = report
                    .dropped_live_for_size
                    .max(read_truncation_notice(&paths));
                let _ =
                    crate::fav_identity::record_uncaptured_entries_blocking(&paths, &file, &here);
                let sidecar = crate::fav_identity::load_sidecar(&paths);
                let has_newly_missing = file.entries.iter().any(|(id, rec)| {
                    if rec.machine != here {
                        return false;
                    }
                    let Some(stored) = sidecar.entries.get(id) else {
                        return false;
                    };
                    if !stored.has_followable_identity() || stored.gone.is_some() {
                        return false;
                    }
                    let lp = expand_tilde_for_host(&rec.path, paths.home());
                    match std::fs::metadata(&lp) {
                        Ok(meta) => (rec.kind == FavoriteKind::Dir) != meta.is_dir(),
                        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
                    }
                });
                Ok((file, dropped, sidecar, has_newly_missing))
            }
        })
        .await?;

    let waited = crate::fav_identity::maybe_refresh_for_list(
        ctx.node(),
        ctx.door(),
        ctx.device().map(str::to_owned),
        ctx.credential_expires(),
        has_newly_missing_local,
    )
    .await;
    if waited {
        let paths_reload = ctx.paths().clone();
        if let Ok((reloaded_file, reloaded_dropped, reloaded_sidecar)) =
            blocking("fav.list", move || {
                let (file, report) = load_favorites_compacted(&paths_reload)?;
                let dropped = report
                    .dropped_live_for_size
                    .max(read_truncation_notice(&paths_reload));
                let sidecar = crate::fav_identity::load_sidecar(&paths_reload);
                Ok((file, dropped, sidecar))
            })
            .await
        {
            favorites = reloaded_file;
            dropped = reloaded_dropped;
            sidecar = reloaded_sidecar;
        }
    }

    let mut entries = Vec::new();
    for (id, record) in &favorites.entries {
        if let Some(ref want_machine) = args.machine
            && record.machine != *want_machine
        {
            continue;
        }
        if let Some(want_pinned) = args.pinned
            && record.pinned != want_pinned
        {
            continue;
        }
        let Some(vis) = check_visibility(ctx, record) else {
            continue;
        };
        let sidecar_gone = sidecar.entries.get(id).and_then(|s| s.gone.as_deref());
        entries.push(view_of(
            id,
            record,
            &here,
            vis.local_checked.as_deref(),
            sidecar_gone,
            vis.note,
        ));
    }
    // Pinned first, then newest added first, then id for deterministic ordering.
    entries.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.added_at.cmp(&a.added_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    let truncated_by_size = dropped > 0;
    let notice = truncated_by_size.then(|| format_truncation_notice(dropped));
    Ok(ListResult {
        entries,
        truncated_by_size,
        notice,
    })
}

/// Arguments of `fav.add`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddArgs {
    /// Fleet machine holding `path`; defaults to this node.
    #[serde(default)]
    machine: Option<String>,
    /// Absolute or `~`-prefixed path to star.
    path: String,
    /// Whether `path` is a `file` or `dir`. Detected automatically for existing paths on this node.
    #[serde(default)]
    kind: Option<FavoriteKind>,
    /// Optional display label.
    #[serde(default)]
    label: Option<String>,
    /// Pin this favourite to the top of Files (default `false`).
    #[serde(default)]
    pinned: bool,
}

/// Result of `fav.add`.
#[derive(Debug, Serialize)]
struct AddResult {
    entry: FavoriteView,
    existing: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    fleet: BTreeMap<String, FleetPushOutcome>,
}

async fn add(ctx: &Ctx, args: AddArgs) -> Result<AddResult, ToolError> {
    let here = ctx.node_name().to_owned();
    let machine = match args.machine {
        Some(m) => {
            validate_machine_name(&m).map_err(|reason| {
                ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!("fav.add: `machine` {m:?} is not valid: {reason}."),
                )
            })?;
            m
        }
        None => here.clone(),
    };
    let had_trailing_sep = args.path.ends_with('/') || args.path.ends_with('\\');
    let peer_os = if machine == here {
        Some(TargetOs::HOST)
    } else {
        fleet_machine_os(ctx.paths(), &machine)
    };
    validate_path_for_os(&args.path, peer_os).map_err(|reason| {
        ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("fav.add: `path`: {reason}."),
        )
    })?;
    // Store the path exactly as given.
    let stored_path = args.path;
    let label = match args.label {
        Some(raw) => {
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() {
                None
            } else {
                validate_label(&trimmed).map_err(|reason| {
                    ErrorBody::new(
                        ErrorCode::InvalidArgs,
                        format!("fav.add: `label`: {reason}."),
                    )
                })?;
                Some(trimmed)
            }
        }
        None => None,
    };

    let local_checked = if machine == here {
        Some(ctx.grant().check_path(&stored_path, Access::Read)?)
    } else if let Some(roots) = ctx.grant().roots() {
        let root_strs: Vec<&str> = roots.iter().map(|r| r.as_str()).collect();
        if !remote_path_within_roots(&stored_path, &root_strs, peer_os) {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                format!(
                    "{} may not add favourite {} on {}: path is outside the role's allowed paths.",
                    ctx.principal(),
                    stored_path,
                    machine
                ),
            ));
        }
        None
    } else {
        None
    };

    let detected_kind = match args.kind {
        Some(kind) => kind,
        None => match local_checked.as_deref() {
            Some(local_path) => match std::fs::metadata(local_path) {
                Ok(meta) if meta.is_dir() => FavoriteKind::Dir,
                Ok(_) => FavoriteKind::File,
                Err(_) if had_trailing_sep => FavoriteKind::Dir,
                Err(_) => FavoriteKind::File,
            },
            None => {
                if had_trailing_sep {
                    FavoriteKind::Dir
                } else {
                    FavoriteKind::File
                }
            }
        },
    };

    let paths = ctx.paths().clone();
    let principal = ctx.principal().to_owned();
    let node_name = here.clone();
    let pinned_arg = args.pinned;
    let (id, record, existing) = blocking("fav.add", move || {
        let lock_path = favorites_lock_path(&paths);
        let _held = acquire_favorites_lock(&lock_path)?;

        let target = paths.config_file(FavoritesFile::FILE);
        let bytes_before = read_optional_bytes(&target)?;
        let mut file = match bytes_before.as_deref() {
            Some(bytes) => parse_favorites_bytes_lenient(&target, bytes)?,
            None => FavoritesFile::default(),
        };
        let now = Timestamp::now();
        let floor = build_time_floor();
        let _ = compact_favorites(&mut file);

        // Deterministic target-derived id: two offline machines starring the same `(machine, path)`
        // produce the exact same id and converge to one entry on sync.
        let derived_id = favorite_id(&machine, &stored_path);
        let existing_id = if file.entries.contains_key(&derived_id) {
            Some(derived_id.clone())
        } else {
            file.entries
                .iter()
                .find(|(_, rec)| rec.machine == machine && rec.path == stored_path)
                .map(|(id, _)| id.clone())
        };

        let (id, record, existing) = if let Some(existing_id) = existing_id {
            let rec = file.entries.get_mut(&existing_id).ok_or_else(|| {
                ErrorBody::new(ErrorCode::Internal, "Favourite entry disappeared under lock.")
            })?;
            let stamp = format_timestamp(effective_stamp(now, Some(&rec.updated_at), floor));
            if label.is_some() && label != rec.label {
                rec.label = label;
                rec.label_updated_at = stamp.clone();
                rec.label_updated_on = node_name.clone();
            }
            if pinned_arg && !rec.pinned {
                rec.pinned = true;
                rec.pinned_updated_at = stamp.clone();
                rec.pinned_updated_on = node_name.clone();
            }
            rec.updated_at = stamp;
            rec.updated_on = node_name;
            (existing_id, rec.clone(), true)
        } else {
            if file.entries.len() >= MAX_LOCAL_LIVE_FAVORITES {
                let count = file.entries.len();
                return Err(ErrorBody::new(
                    ErrorCode::Failed,
                    format!(
                        "You already have {count} favourites (limit is {MAX_LOCAL_LIVE_FAVORITES}). Remove some before adding more."
                    ),
                )
                .with_hint("Run `fav.remove` to remove favourites you no longer need."));
            }
            let prev_removed_at = file
                .removed
                .remove(&derived_id)
                .map(|tomb| tomb.removed_at);
            let stamp = format_timestamp(effective_stamp(now, prev_removed_at.as_deref(), floor));
            let record = FavoriteRecord {
                machine,
                path: stored_path,
                kind: detected_kind,
                label,
                pinned: pinned_arg,
                added_at: stamp.clone(),
                added_by: principal,
                updated_at: stamp.clone(),
                updated_on: node_name.clone(),
                label_updated_at: stamp.clone(),
                label_updated_on: node_name.clone(),
                pinned_updated_at: stamp,
                pinned_updated_on: node_name,
            };
            file.entries.insert(derived_id.clone(), record.clone());
            (derived_id, record, false)
        };

        let _ = compact_tombstones(&mut file);
        file.validate().map_err(|reason| {
            ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("favorites.toml validation failed: {reason}."),
            )
        })?;
        let canonical = file.to_toml_string();
        if canonical.len() > MAX_FAVORITES_BYTES {
            return Err(favorites_size_limit_error(canonical.len()));
        }
        write_backup_if_present(&paths, bytes_before.as_deref())?;
        write_favorites_atomically(&target, &canonical)?;
        Ok((id, record, existing))
    })
    .await?;

    if let Some(ref local_path) = local_checked {
        let paths_id = ctx.paths().clone();
        let id_copy = id.clone();
        let rec_copy = record.clone();
        let lp_copy = local_path.clone();
        let _ = blocking("fav.add.identity", move || {
            crate::fav_identity::record_entry_blocking(&paths_id, &id_copy, &rec_copy, &lp_copy);
            Ok(())
        })
        .await;
    }

    let fleet = push_favorites_to_fleet(
        ctx.node(),
        ctx.door(),
        ctx.device().map(str::to_owned),
        ctx.credential_expires(),
    )
    .await;

    Ok(AddResult {
        entry: view_of(&id, &record, &here, local_checked.as_deref(), None, None),
        existing,
        fleet,
    })
}

/// Arguments of `fav.set`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetArgs {
    /// Identifier of the favourite returned by `fav.list` or `fav.add`.
    id: String,
    /// New display label; pass `""` to clear the label. Omit to leave unchanged.
    #[serde(default)]
    label: Option<String>,
    /// Pin (`true`) or unpin (`false`). Omit to leave unchanged.
    #[serde(default)]
    pinned: Option<bool>,
}

/// Result of `fav.set`.
#[derive(Debug, Serialize)]
struct SetResult {
    entry: FavoriteView,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    fleet: BTreeMap<String, FleetPushOutcome>,
}

async fn set(ctx: &Ctx, args: SetArgs) -> Result<SetResult, ToolError> {
    validate_id(&args.id).map_err(|reason| {
        ErrorBody::new(ErrorCode::InvalidArgs, format!("fav.set: `id`: {reason}."))
    })?;
    if args.label.is_none() && args.pinned.is_none() {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "fav.set requires at least one of `label` or `pinned`.",
        )
        .with_hint("Pass `label` and/or `pinned` to update the favourite."));
    }
    let next_label = match args.label {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() {
                Some(None)
            } else {
                validate_label(&trimmed).map_err(|reason| {
                    ErrorBody::new(
                        ErrorCode::InvalidArgs,
                        format!("fav.set: `label`: {reason}."),
                    )
                })?;
                Some(Some(trimmed))
            }
        }
    };

    // Check visibility against the caller's grant before mutating.
    let paths_for_check = ctx.paths().clone();
    let existing_file = blocking("fav.set", move || load_favorites(&paths_for_check)).await?;
    let Some(preview) = existing_file.entries.get(&args.id) else {
        return Err(not_found_fav(&args.id));
    };
    let Some(vis) = check_visibility(ctx, preview) else {
        return Err(not_found_fav(&args.id));
    };

    let here = ctx.node_name().to_owned();
    let node_name = here.clone();
    let id = args.id.clone();
    let next_pinned = args.pinned;
    let paths = ctx.paths().clone();

    let updated = blocking("fav.set", move || {
        let lock_path = favorites_lock_path(&paths);
        let _held = acquire_favorites_lock(&lock_path)?;
        let target = paths.config_file(FavoritesFile::FILE);
        let bytes_before = read_optional_bytes(&target)?;
        let mut file = match bytes_before.as_deref() {
            Some(bytes) => parse_favorites_bytes_lenient(&target, bytes)?,
            None => FavoritesFile::default(),
        };
        let now = Timestamp::now();
        let floor = build_time_floor();
        let _ = compact_favorites(&mut file);

        let rec = file
            .entries
            .get_mut(&id)
            .ok_or_else(|| not_found_fav(&id))?;
        let stamp = format_timestamp(effective_stamp(now, Some(&rec.updated_at), floor));
        if let Some(label_update) = next_label {
            rec.label = label_update;
            rec.label_updated_at = stamp.clone();
            rec.label_updated_on = node_name.clone();
        }
        if let Some(pinned_update) = next_pinned {
            rec.pinned = pinned_update;
            rec.pinned_updated_at = stamp.clone();
            rec.pinned_updated_on = node_name.clone();
        }
        rec.updated_at = stamp;
        rec.updated_on = node_name;
        let out = rec.clone();

        let _ = compact_tombstones(&mut file);
        file.validate().map_err(|reason| {
            ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("favorites.toml validation failed: {reason}."),
            )
        })?;
        let canonical = file.to_toml_string();
        if canonical.len() > MAX_FAVORITES_BYTES {
            return Err(favorites_size_limit_error(canonical.len()));
        }
        write_backup_if_present(&paths, bytes_before.as_deref())?;
        write_favorites_atomically(&target, &canonical)?;
        Ok(out)
    })
    .await?;

    if let Some(ref local_path) = vis.local_checked {
        let paths_id = ctx.paths().clone();
        let id_copy = args.id.clone();
        let rec_copy = updated.clone();
        let lp_copy = local_path.clone();
        let _ = blocking("fav.set.identity", move || {
            crate::fav_identity::record_entry_blocking(&paths_id, &id_copy, &rec_copy, &lp_copy);
            Ok(())
        })
        .await;
    }

    let fleet = push_favorites_to_fleet(
        ctx.node(),
        ctx.door(),
        ctx.device().map(str::to_owned),
        ctx.credential_expires(),
    )
    .await;

    Ok(SetResult {
        entry: view_of(
            &args.id,
            &updated,
            &here,
            vis.local_checked.as_deref(),
            None,
            vis.note,
        ),
        fleet,
    })
}

/// Arguments of `fav.remove`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RemoveArgs {
    /// Identifier of the favourite to remove.
    id: String,
}

/// Result of `fav.remove`.
#[derive(Debug, Serialize)]
struct RemoveResult {
    id: String,
    removed: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    fleet: BTreeMap<String, FleetPushOutcome>,
}

async fn remove(ctx: &Ctx, args: RemoveArgs) -> Result<RemoveResult, ToolError> {
    validate_id(&args.id).map_err(|reason| {
        ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("fav.remove: `id`: {reason}."),
        )
    })?;

    // If the entry is currently live, ensure the caller is allowed to see it before removing.
    let paths_for_check = ctx.paths().clone();
    let existing_file = blocking("fav.remove", move || load_favorites(&paths_for_check)).await?;
    if let Some(preview) = existing_file.entries.get(&args.id)
        && check_visibility(ctx, preview).is_none()
    {
        return Err(not_found_fav(&args.id));
    }

    let id = args.id.clone();
    let node_name = ctx.node_name().to_owned();
    let paths = ctx.paths().clone();

    let changed = blocking("fav.remove", move || {
        let lock_path = favorites_lock_path(&paths);
        let _held = acquire_favorites_lock(&lock_path)?;
        let target = paths.config_file(FavoritesFile::FILE);
        let bytes_before = read_optional_bytes(&target)?;
        let mut file = match bytes_before.as_deref() {
            Some(bytes) => parse_favorites_bytes_lenient(&target, bytes)?,
            None => FavoritesFile::default(),
        };
        let now = Timestamp::now();
        let floor = build_time_floor();
        let _ = compact_favorites(&mut file);

        if let Some(prev) = file.entries.remove(&id) {
            let removed_id = id.clone();
            let stamp = format_timestamp(effective_stamp(now, Some(&prev.updated_at), floor));
            file.removed.insert(
                id,
                FavoriteTombstone {
                    removed_at: stamp,
                    removed_on: node_name,
                },
            );
            let compact = compact_favorites(&mut file);
            file.validate().map_err(|reason| {
                ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!("favorites.toml validation failed: {reason}."),
                )
            })?;
            let canonical = file.to_toml_string();
            write_backup_if_present(&paths, bytes_before.as_deref())?;
            write_favorites_atomically(&target, &canonical)?;
            crate::fav_identity::remove_entries_blocking(&paths, &[removed_id]);
            if compact.dropped_live_for_size == 0 && file.entries.len() < MAX_LOCAL_LIVE_FAVORITES {
                clear_truncation_notice(&paths);
            }
            Ok(true)
        } else if file.removed.contains_key(&id) {
            Ok(false)
        } else {
            Err(not_found_fav(&id))
        }
    })
    .await?;

    let fleet = push_favorites_to_fleet(
        ctx.node(),
        ctx.door(),
        ctx.device().map(str::to_owned),
        ctx.credential_expires(),
    )
    .await;

    Ok(RemoveResult {
        id: args.id,
        removed: changed,
        fleet,
    })
}

fn not_found_fav(id: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::NotFound,
        format!("There is no favourite with id {id:?}."),
    )
    .with_hint("Run `fav.list` to see the current favourites.")
    .with_details(json!({"id": id}))
}

/// Monotonic clock and sleep abstraction for [`PushCoalescer`] so unit tests can drive burst
/// coalescing windows deterministically without wall-clock sleeps.
trait PushClock: Send + Sync + 'static {
    fn now(&self) -> Duration;
    fn sleep_until(&self, deadline: Duration) -> legion_core::BoxFuture<'static, ()>;
}

struct RealPushClock {
    origin: Instant,
}

impl RealPushClock {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl PushClock for RealPushClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn sleep_until(&self, deadline: Duration) -> legion_core::BoxFuture<'static, ()> {
        let target = tokio::time::Instant::from_std(self.origin + deadline);
        Box::pin(tokio::time::sleep_until(target))
    }
}

struct PushCoalescer {
    state: tokio::sync::Mutex<PushState>,
    settled: tokio::sync::Notify,
    clock: Arc<dyn PushClock>,
}

impl PushCoalescer {
    fn with_clock(clock: Arc<dyn PushClock>) -> Self {
        Self {
            state: tokio::sync::Mutex::new(PushState::default()),
            settled: tokio::sync::Notify::new(),
            clock,
        }
    }

    #[cfg(test)]
    async fn wait_settled(&self) {
        loop {
            let notified = self.settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let guard = self.state.lock().await;
                if !guard.in_flight && !guard.dirty && !guard.trailing_scheduled {
                    return;
                }
            }
            notified.await;
        }
    }
}

#[derive(Default)]
struct PushState {
    in_flight: bool,
    dirty: bool,
    trailing_scheduled: bool,
    last_completed: Option<Duration>,
    pending_ctx: Option<PendingPushCtx>,
}

#[derive(Clone)]
struct PendingPushCtx {
    node: Node,
    door: Door,
    device: Option<String>,
    credential_expires: Option<Timestamp>,
}

fn coalescer_map() -> &'static StdMutex<HashMap<PathBuf, Arc<PushCoalescer>>> {
    static MAP: OnceLock<StdMutex<HashMap<PathBuf, Arc<PushCoalescer>>>> = OnceLock::new();
    MAP.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn coalescer_for(state_dir: &Path) -> Arc<PushCoalescer> {
    let mut guard = coalescer_map().lock().unwrap_or_else(|p| p.into_inner());
    Arc::clone(
        guard
            .entry(state_dir.to_path_buf())
            .or_insert_with(|| Arc::new(PushCoalescer::with_clock(Arc::new(RealPushClock::new())))),
    )
}

/// Pushes `favorites.toml` to every reachable peer in `fleet.toml` with node authority,
/// rate-limiting and coalescing rapid bursts on the same node into a single trailing push.
pub async fn push_favorites_to_fleet(
    node: &Node,
    door: Door,
    device: Option<String>,
    credential_expires: Option<Timestamp>,
) -> BTreeMap<String, FleetPushOutcome> {
    push_favorites_with_interval(
        node,
        door,
        device,
        credential_expires,
        FAV_PUSH_MIN_INTERVAL,
    )
    .await
}

async fn push_favorites_with_interval(
    node: &Node,
    door: Door,
    device: Option<String>,
    credential_expires: Option<Timestamp>,
    min_interval: Duration,
) -> BTreeMap<String, FleetPushOutcome> {
    let peers = fleet_peer_names(node.paths(), &node.name());
    if peers.is_empty() {
        return BTreeMap::new();
    }
    let coalescer = coalescer_for(node.paths().state_dir());
    let pending_ctx = PendingPushCtx {
        node: node.clone(),
        door,
        device: device.clone(),
        credential_expires,
    };

    let run_now = {
        let mut guard = coalescer.state.lock().await;
        let now = coalescer.clock.now();
        let within_cooldown = guard
            .last_completed
            .is_some_and(|t| now.saturating_sub(t) < min_interval);
        if guard.in_flight || within_cooldown {
            guard.dirty = true;
            guard.pending_ctx = Some(pending_ctx);
            if !guard.in_flight && !guard.trailing_scheduled {
                guard.trailing_scheduled = true;
                let wake_at = guard
                    .last_completed
                    .map_or(now, |t| t.saturating_add(min_interval));
                spawn_trailing_push(Arc::clone(&coalescer), wake_at, min_interval);
            }
            false
        } else {
            guard.in_flight = true;
            guard.dirty = false;
            true
        }
    };

    if !run_now {
        return BTreeMap::new();
    }

    let outcomes = execute_favorites_push(node, door, device, credential_expires, &peers).await;

    let mut guard = coalescer.state.lock().await;
    let completed_at = coalescer.clock.now();
    guard.in_flight = false;
    guard.last_completed = Some(completed_at);
    if guard.dirty && !guard.trailing_scheduled {
        guard.trailing_scheduled = true;
        spawn_trailing_push(
            Arc::clone(&coalescer),
            completed_at.saturating_add(min_interval),
            min_interval,
        );
    } else if !guard.dirty && !guard.trailing_scheduled {
        coalescer.settled.notify_waiters();
    }
    outcomes
}

fn spawn_trailing_push(
    coalescer: Arc<PushCoalescer>,
    initial_deadline: Duration,
    min_interval: Duration,
) {
    tokio::spawn(async move {
        let mut deadline = initial_deadline;
        loop {
            if deadline > coalescer.clock.now() {
                coalescer.clock.sleep_until(deadline).await;
            }
            let maybe_ctx = {
                let mut guard = coalescer.state.lock().await;
                if guard.in_flight {
                    guard.trailing_scheduled = false;
                    return;
                }
                if !guard.dirty {
                    guard.trailing_scheduled = false;
                    coalescer.settled.notify_waiters();
                    return;
                }
                guard.dirty = false;
                guard.in_flight = true;
                guard.pending_ctx.take()
            };

            if let Some(pctx) = maybe_ctx {
                let peers = fleet_peer_names(pctx.node.paths(), &pctx.node.name());
                if !peers.is_empty() {
                    let _ = execute_favorites_push(
                        &pctx.node,
                        pctx.door,
                        pctx.device,
                        pctx.credential_expires,
                        &peers,
                    )
                    .await;
                }
            }

            let mut guard = coalescer.state.lock().await;
            let completed_at = coalescer.clock.now();
            guard.in_flight = false;
            guard.last_completed = Some(completed_at);
            if guard.dirty {
                deadline = completed_at.saturating_add(min_interval);
            } else {
                guard.trailing_scheduled = false;
                coalescer.settled.notify_waiters();
                return;
            }
        }
    });
}

async fn execute_favorites_push(
    node: &Node,
    door: Door,
    device: Option<String>,
    credential_expires: Option<Timestamp>,
    peers: &[String],
) -> BTreeMap<String, FleetPushOutcome> {
    let all_not_reached = |reason: &str| -> BTreeMap<String, FleetPushOutcome> {
        peers
            .iter()
            .map(|peer| (peer.clone(), FleetPushOutcome::not_reached(reason)))
            .collect()
    };
    if node.registry().get("fleet.sync").is_none() {
        return all_not_reached(
            "fleet.sync is not available on this node; run `legion fleet.sync direction=push documents='[\"favorites.toml\"]'` manually",
        );
    }
    let args = json!({
        "direction": "push",
        "documents": [FavoritesFile::FILE],
        "timeout_s": push_timeout_s(FAV_PUSH_TIMEOUT_S),
    });
    let mut call = Call::new(door, "fleet.sync", args);
    call.pinned = Some(OWNER.to_owned());
    call.device = device;
    call.credential_expires = credential_expires;
    let reply = node.call(call).await;
    match reply {
        Ok(value) => {
            let mut outcomes = parse_favorites_push_outcomes(&value);
            for peer in peers {
                outcomes.entry(peer.clone()).or_insert_with(|| {
                    FleetPushOutcome::not_reached("machine did not finish syncing favorites.toml")
                });
            }
            outcomes
        }
        Err(error) => all_not_reached(&error.message),
    }
}

fn parse_favorites_push_outcomes(sync_result: &Value) -> BTreeMap<String, FleetPushOutcome> {
    let mut out = BTreeMap::new();
    let Some(results) = sync_result.get("results").and_then(Value::as_object) else {
        return out;
    };
    for (machine, docs) in results {
        let doc_outcome = docs.get(FavoritesFile::FILE);
        let status = doc_outcome
            .and_then(|d| d.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("error");
        let outcome = if matches!(status, "same" | "pushed" | "pulled") {
            FleetPushOutcome::synced()
        } else {
            let reason = doc_outcome
                .and_then(|d| {
                    d.get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .or_else(|| d.get("detail").and_then(Value::as_str))
                })
                .unwrap_or("machine did not finish syncing favorites.toml");
            FleetPushOutcome::not_reached(reason)
        };
        out.insert(machine.clone(), outcome);
    }
    out
}

/// Formats a `favorites.toml` RFC 3339 UTC timestamp to millisecond precision.
pub fn format_timestamp(ts: Timestamp) -> String {
    ts.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// Build-time floor used so a machine with an unset clock (such as 1970-01-01 on a Raspberry Pi
/// before NTP sync) never stamps edits in the distant past.
pub fn build_time_floor() -> Timestamp {
    let secs: i64 = option_env!("LEGION_BUILD_TIME_SECS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_735_689_600);
    Timestamp::from_second(secs).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// Computes `max(now, prev + 1 ms, build_floor)` so local edits always advance past earlier stamps
/// and never stamp before the binary's build time when the host clock is unset.
pub fn effective_stamp(now: Timestamp, prev: Option<&str>, build_floor: Timestamp) -> Timestamp {
    let min_next = prev
        .and_then(|p| p.parse::<Timestamp>().ok())
        .and_then(|p| p.checked_add(jiff::SignedDuration::from_millis(1)).ok());
    let mut chosen = now.max(build_floor);
    if let Some(next) = min_next
        && next > chosen
    {
        chosen = next;
    }
    chosen
}

/// Strips a Windows extended-length verbatim prefix (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share\...` -> `\\server\share\...`) when present.
pub(crate) fn strip_windows_verbatim_prefix_str(path: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") {
            return std::borrow::Cow::Owned(format!(r"\\{}", &rest[4..]));
        }
        if is_windows_drive_path(rest) {
            return std::borrow::Cow::Borrowed(rest);
        }
    }
    std::borrow::Cow::Borrowed(path)
}

/// Canonicalizes the longest existing ancestor of `path_str` on disk (stripping any Windows
/// `\\?\` prefix) and re-appends the remaining tail components. Returns `None` if no ancestor
/// exists or canonicalization fails.
fn canonicalize_existing_ancestor(path_str: &str) -> Option<String> {
    let cleaned = strip_windows_verbatim_prefix_str(path_str);
    let p = Path::new(cleaned.as_ref());
    let mut cur = p;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            let mut out = PathBuf::from(legion_os::file_id::strip_windows_verbatim_prefix(
                canon.to_str()?,
            ));
            for comp in tail.iter().rev() {
                out.push(comp);
            }
            return out.to_str().map(str::to_owned);
        }
        let name = cur.file_name()?.to_os_string();
        tail.push(name);
        cur = cur.parent()?;
    }
}

fn path_base_name(path: &str) -> Option<&str> {
    let cleaned = strip_windows_verbatim_prefix_str(path);
    let trimmed = trim_redundant_trailing_sep(cleaned.as_ref());
    if trimmed == "/" || trimmed == "~" || (is_windows_drive_path(trimmed) && trimmed.len() <= 3) {
        return None;
    }
    let sep_pos = if is_windows_drive_path(trimmed) || is_windows_unc_path(trimmed) {
        trimmed.rfind(['\\', '/'])
    } else {
        trimmed.rfind('/')
    };
    let tail = match sep_pos {
        Some(idx) => &trimmed[idx + 1..],
        None => trimmed,
    };
    if tail.is_empty() {
        return None;
    }
    let trimmed_orig = path.trim_end_matches(['/', '\\']);
    trimmed_orig.get(trimmed_orig.len().saturating_sub(tail.len())..)
}

/// Returns true when `label` is an automatic default label equal to the old file's base name or
/// folder display name (such as `"Home"` for `~` or the user's home directory), so rewriting the
/// moved entry itself drops the stale default label rather than freezing the old name.
fn label_matches_old_name(label: &str, old_path: &str, home: Option<&str>) -> bool {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return true;
    }
    let cleaned = strip_windows_verbatim_prefix_str(old_path);
    let trimmed_path = trim_redundant_trailing_sep(cleaned.as_ref());
    if trimmed == trimmed_path {
        return true;
    }
    let is_home = trimmed_path == "~"
        || home.is_some_and(|h| {
            normalize_path_for_id(&expand_tilde_with_home(trimmed_path, Some(h)))
                == normalize_path_for_id(h)
        });
    if is_home && (trimmed == "Home" || trimmed == "~") {
        return true;
    }
    if let Some(base) = path_base_name(old_path) {
        if trimmed == base {
            return true;
        }
        if (is_windows_drive_path(trimmed_path) || is_windows_unc_path(trimmed_path))
            && trimmed.eq_ignore_ascii_case(base)
        {
            return true;
        }
    }
    false
}

/// Normalizes a favourite path for deterministic ID derivation without altering the verbatim
/// stored path string.
///
/// Strips Windows verbatim prefixes (`\\?\`) and redundant trailing path separators (preserving
/// roots like `/`, `~`, `C:/`), collapses repeated separators, and normalizes Windows separators
/// and drive/UNC host case.
fn normalize_path_for_id(path: &str) -> String {
    let stripped = strip_windows_verbatim_prefix_str(path);
    let path = stripped.as_ref();
    if path == "~" {
        return "~".to_owned();
    }
    if is_windows_unc_path(path) {
        let rest = path.strip_prefix("\\\\").unwrap_or(path);
        let mut parts = rest
            .split(['\\', '/'])
            .filter(|s| !s.is_empty() && *s != ".");
        let server = parts.next().unwrap_or_default().to_ascii_lowercase();
        let share = parts.next().unwrap_or_default().to_ascii_lowercase();
        let mut out = format!("//{server}/{share}");
        for seg in parts {
            out.push('/');
            out.push_str(&seg.to_ascii_lowercase());
        }
        return out;
    }
    if is_windows_drive_path(path) {
        let drive = (path.as_bytes()[0] as char).to_ascii_lowercase();
        let segs: Vec<String> = path[3..]
            .split(['\\', '/'])
            .filter(|s| !s.is_empty() && *s != ".")
            .map(str::to_ascii_lowercase)
            .collect();
        if segs.is_empty() {
            return format!("{drive}:/");
        }
        return format!("{drive}:/{}", segs.join("/"));
    }
    if let Some(rest) = path.strip_prefix("~\\").or_else(|| path.strip_prefix("~/")) {
        let is_win = path.starts_with("~\\");
        let segs: Vec<&str> = if is_win {
            rest.split(['\\', '/'])
                .filter(|s| !s.is_empty() && *s != ".")
                .collect()
        } else {
            rest.split('/')
                .filter(|s| !s.is_empty() && *s != ".")
                .collect()
        };
        if segs.is_empty() {
            return "~".to_owned();
        }
        return format!("~/{}", segs.join("/"));
    }
    if let Some(rest) = path.strip_prefix('/') {
        let segs: Vec<&str> = rest
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        if segs.is_empty() {
            return "/".to_owned();
        }
        return format!("/{}", segs.join("/"));
    }
    path.to_owned()
}

fn expand_tilde_with_home(path: &str, home: Option<&str>) -> String {
    let stripped = strip_windows_verbatim_prefix_str(path);
    let path = stripped.as_ref();
    let Some(home_raw) = home.filter(|h| !h.is_empty()) else {
        return path.to_owned();
    };
    let home_stripped = strip_windows_verbatim_prefix_str(home_raw);
    let home = home_stripped.as_ref();
    if path == "~" {
        return home.to_owned();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        let trimmed_home = home.trim_end_matches(['/', '\\']);
        let sep = if is_windows_drive_path(home) || is_windows_unc_path(home) {
            '\\'
        } else {
            '/'
        };
        if rest.is_empty() {
            return home.to_owned();
        }
        return format!("{trimmed_home}{sep}{rest}");
    }
    path.to_owned()
}

/// Extracts the path segments after its root (`/` / `~` / `C:/` / `\\server\share`), preserving
/// each segment's original casing.
fn path_segments_after_root(path: &str) -> Vec<&str> {
    let path = if let Some(rest) = path.strip_prefix(r"\\?\") {
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") {
            return rest[4..]
                .split(['\\', '/'])
                .filter(|s| !s.is_empty() && *s != ".")
                .skip(2)
                .collect();
        } else if is_windows_drive_path(rest) {
            rest
        } else {
            path
        }
    } else {
        path
    };
    if path == "~" {
        return Vec::new();
    }
    if is_windows_unc_path(path) {
        let rest = path.strip_prefix("\\\\").unwrap_or(path);
        return rest
            .split(['\\', '/'])
            .filter(|s| !s.is_empty() && *s != ".")
            .skip(2)
            .collect();
    }
    if is_windows_drive_path(path) {
        return path[3..]
            .split(['\\', '/'])
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
    }
    if let Some(rest) = path.strip_prefix("~\\") {
        return rest
            .split(['\\', '/'])
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return rest
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
    }
    if let Some(rest) = path.strip_prefix('/') {
        return rest
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
    }
    Vec::new()
}

fn trim_redundant_trailing_sep(path: &str) -> &str {
    if path == "/" || path == "~" {
        return path;
    }
    if is_windows_drive_path(path) && path.len() == 3 {
        return path;
    }
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return "/";
    }
    if is_windows_drive_path(path) && trimmed.len() == 2 {
        return &path[..3];
    }
    trimmed
}

fn volume_case_insensitive(path_str: &str, home: Option<&str>) -> bool {
    let cleaned = strip_windows_verbatim_prefix_str(path_str);
    if is_windows_drive_path(cleaned.as_ref()) || is_windows_unc_path(cleaned.as_ref()) {
        return true;
    }
    let expanded = expand_tilde_with_home(cleaned.as_ref(), home);
    legion_xfer::case_insensitive(Path::new(&expanded)).unwrap_or(cfg!(target_os = "macos"))
}

fn normalize_path_for_match(path: &str, fold_case: bool) -> String {
    let norm = normalize_path_for_id(path);
    if fold_case { norm.to_lowercase() } else { norm }
}

fn path_matches_target_with_case(
    stored: &str,
    target: &str,
    is_dir: bool,
    home: Option<&str>,
    fold_case: bool,
) -> bool {
    let s_exp = expand_tilde_with_home(stored, home);
    let t_exp = expand_tilde_with_home(target, home);
    let s_norm = normalize_path_for_match(&s_exp, fold_case);
    let t_norm = normalize_path_for_match(&t_exp, fold_case);
    if s_norm == t_norm {
        return true;
    }
    if !is_dir {
        return false;
    }
    if t_norm == "/" || t_norm.ends_with(":/") {
        s_norm.starts_with(&t_norm) && s_norm.len() > t_norm.len()
    } else {
        s_norm
            .strip_prefix(&t_norm)
            .is_some_and(|rest| rest.starts_with('/'))
    }
}

fn prefer_tilde_base(stored: &str, to: &str, home: Option<&str>) -> String {
    let to_stripped = strip_windows_verbatim_prefix_str(to);
    let to_clean = to_stripped.as_ref();
    let stored_tilde_sep = if stored == "~" || stored.starts_with("~/") {
        Some('/')
    } else if stored.starts_with("~\\") {
        Some('\\')
    } else {
        None
    };
    let (Some(tilde_sep), Some(home)) = (stored_tilde_sep, home.filter(|h| !h.is_empty())) else {
        let expanded = expand_tilde_with_home(to_clean, home);
        return trim_redundant_trailing_sep(&expanded).to_owned();
    };
    let to_exp = expand_tilde_with_home(to_clean, Some(home));
    let to_norm = normalize_path_for_id(&to_exp);
    let home_norm = normalize_path_for_id(home);
    if to_norm == home_norm {
        return "~".to_owned();
    }
    let is_under_home = if home_norm == "/" || home_norm.ends_with(":/") {
        to_norm.starts_with(&home_norm) && to_norm.len() > home_norm.len()
    } else {
        to_norm
            .strip_prefix(&home_norm)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    if !is_under_home {
        return trim_redundant_trailing_sep(&to_exp).to_owned();
    }
    let home_stripped = strip_windows_verbatim_prefix_str(home);
    let home_segs = path_segments_after_root(home_stripped.as_ref());
    let to_segs = path_segments_after_root(&to_exp);
    let rel = &to_segs[home_segs.len().min(to_segs.len())..];
    if rel.is_empty() {
        return "~".to_owned();
    }
    let mut out = String::from("~");
    for seg in rel {
        out.push(tilde_sep);
        out.push_str(seg);
    }
    out
}

/// Returns `(new_path, is_exact_target)` when `stored` matches `from` (either directly or, when
/// `is_dir`, as a descendant of `from`).
fn rewrite_path_for_move_with_case(
    stored: &str,
    from: &str,
    to: &str,
    is_dir: bool,
    home: Option<&str>,
    fold_case: bool,
) -> Option<(String, bool)> {
    if !path_matches_target_with_case(stored, from, is_dir, home, fold_case) {
        return None;
    }
    let s_exp = expand_tilde_with_home(stored, home);
    let f_exp = expand_tilde_with_home(from, home);
    let s_norm = normalize_path_for_match(&s_exp, fold_case);
    let f_norm = normalize_path_for_match(&f_exp, fold_case);

    let base_to = prefer_tilde_base(stored, to, home);
    if s_norm == f_norm {
        return Some((base_to, true));
    }

    let s_segs = path_segments_after_root(&s_exp);
    let f_segs = path_segments_after_root(&f_exp);
    let remaining = &s_segs[f_segs.len().min(s_segs.len())..];
    if remaining.is_empty() {
        return Some((base_to, true));
    }

    let sep = if (is_windows_drive_path(&base_to)
        || is_windows_unc_path(&base_to)
        || base_to.starts_with("~\\"))
        && (base_to.contains('\\') || stored.contains('\\'))
    {
        '\\'
    } else {
        '/'
    };
    let mut out = base_to;
    for seg in remaining {
        if !out.ends_with(['/', '\\']) {
            out.push(sep);
        }
        out.push_str(seg);
    }
    Some((out, false))
}

/// Derives the deterministic favourite identifier for `(machine, path)` as a shortened BLAKE3 digest
/// (`fav-<16 hex>`), so two offline machines starring the same target converge to one entry.
pub fn favorite_id(machine: &str, path: &str) -> String {
    let normalized = normalize_path_for_id(path);
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"legion-fav-v1\0");
    hasher.update(machine.as_bytes());
    hasher.update(b"\0");
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    let hex = digest.to_hex();
    format!("fav-{}", &hex[..16])
}

fn validate_id(id: &str) -> Result<(), String> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
    if !ok {
        return Err(format!(
            "{id:?} is not a valid favourite id (use 1..=64 lowercase letters, digits, - or _)"
        ));
    }
    Ok(())
}

fn validate_machine_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
    if !ok {
        return Err(
            "use 1..=64 lowercase letters, digits, - or _, starting with a letter or digit"
                .to_owned(),
        );
    }
    Ok(())
}

fn validate_node_stamp(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !ok {
        return Err(format!("{name:?} is not a valid node stamp name"));
    }
    Ok(())
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn is_windows_unc_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("\\\\") else {
        return false;
    };
    let mut parts = rest.split(['\\', '/']).filter(|s| !s.is_empty());
    parts.next().is_some() && parts.next().is_some()
}

fn is_tilde_path(path: &str, windows_sep: bool) -> bool {
    path == "~" || path.starts_with("~/") || (windows_sep && path.starts_with("~\\"))
}

fn is_windows_device_or_verbatim_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 4
        && (bytes[0] == b'\\' || bytes[0] == b'/')
        && (bytes[1] == b'\\' || bytes[1] == b'/')
        && (bytes[2] == b'?' || bytes[2] == b'.')
        && (bytes[3] == b'\\' || bytes[3] == b'/')
}

fn has_windows_trailing_dot_or_space(path: &str) -> bool {
    let rest = if is_windows_drive_path(path) {
        &path[3..]
    } else if let Some(unc) = path.strip_prefix("\\\\") {
        unc
    } else if let Some(tilde) = path.strip_prefix("~\\").or_else(|| path.strip_prefix("~/")) {
        tilde
    } else {
        path
    };
    rest.split(['\\', '/'])
        .filter(|s| !s.is_empty() && *s != ".")
        .any(|seg| seg.ends_with('.') || seg.ends_with(' '))
}

/// Validates a favourite path according to the operating system of the machine it belongs to.
///
/// - `Some(TargetOs::Unix)`: accepts `/…`, `~`, `~/…`.
/// - `Some(TargetOs::Windows)`: accepts `~`, `~/…`, `~\…`, drive-letter paths (`C:\…`, `C:/…`),
///   and UNC paths (`\\server\share\…`), rejecting Unix-only `/…` paths and Windows path hazards.
/// - `None` (remote OS unknown): accepts absolute forms Legion understands (`/…`, `~`, `~/…`,
///   `~\…`, drive-letter paths, UNC paths) and also refuses Windows hazards (device/verbatim paths
///   `\\?\` / `\\.\`, reserved device names, ADS stream syntax, trailing dots/spaces on Windows
///   paths).
///
/// Always refuses empty strings, over-long paths, control characters, relative paths, and `..`
/// segments.
pub fn validate_path_for_os(path: &str, os: Option<TargetOs>) -> Result<(), String> {
    if path.is_empty() {
        return Err("path must not be empty".to_owned());
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(format!("path exceeds the {MAX_PATH_BYTES} byte limit"));
    }
    if path.chars().any(char::is_control) {
        return Err("path must not contain control characters".to_owned());
    }
    if os != Some(TargetOs::Unix) && is_windows_device_or_verbatim_path(path) {
        return Err("path must not use a Windows device or verbatim prefix".to_owned());
    }
    let valid_root = match os {
        Some(TargetOs::Unix) => path.starts_with('/') || is_tilde_path(path, false),
        Some(TargetOs::Windows) => {
            is_windows_drive_path(path) || is_windows_unc_path(path) || is_tilde_path(path, true)
        }
        None => {
            path.starts_with('/')
                || is_windows_drive_path(path)
                || is_windows_unc_path(path)
                || is_tilde_path(path, true)
        }
    };
    if !valid_root {
        return Err(match os {
            Some(TargetOs::Unix) => "path must be a Unix absolute path or start with ~".to_owned(),
            Some(TargetOs::Windows) => {
                "path must be a Windows drive/UNC path or start with ~".to_owned()
            }
            None => "path must be absolute or start with ~".to_owned(),
        });
    }
    if path.split(['/', '\\']).any(|seg| seg == "..") {
        return Err("path must not contain `..` segments".to_owned());
    }
    if os != Some(TargetOs::Unix) {
        crate::fs::validate_windows_path(path).map_err(|err| err.message)?;
        let windows_shaped = os == Some(TargetOs::Windows)
            || is_windows_drive_path(path)
            || is_windows_unc_path(path)
            || path.starts_with("~\\");
        if windows_shaped && has_windows_trailing_dot_or_space(path) {
            return Err("Windows path segments must not end with a dot or space".to_owned());
        }
    }
    Ok(())
}

/// Validates a path already stored in `favorites.toml`.
///
/// Only enforces fundamental structural safety (non-empty, length, no control characters, no `..`)
/// so an existing entry is never silently rejected or hidden merely because its path belongs to a
/// different OS or violates a creation-time hazard check; the user can always list it and remove
/// it by id.
fn validate_stored_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("path must not be empty".to_owned());
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(format!("path exceeds the {MAX_PATH_BYTES} byte limit"));
    }
    if path.chars().any(char::is_control) {
        return Err("path must not contain control characters".to_owned());
    }
    let has_root = path.starts_with('/')
        || is_windows_drive_path(path)
        || is_windows_unc_path(path)
        || is_tilde_path(path, true);
    if !has_root {
        return Err("path must be absolute or start with ~".to_owned());
    }
    // Hardly a path has two dots at all, and this runs for every entry of every read.
    if path.contains("..") && path.split(['/', '\\']).any(|seg| seg == "..") {
        return Err("path must not contain `..` segments".to_owned());
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedRemotePath {
    Unix(Vec<String>),
    TildeRoot,
    TildeUnix(Vec<String>),
    TildeWindows(Vec<String>),
    WindowsDrive(char, Vec<String>),
    WindowsUnc(String, String, Vec<String>),
}

fn parse_remote_path(path: &str, os: Option<TargetOs>) -> Option<ParsedRemotePath> {
    validate_path_for_os(path, os).ok()?;
    let normalize_segs = |rest: &str, split_backslash: bool, fold_case: bool| -> Vec<String> {
        let iter: Box<dyn Iterator<Item = &str>> = if split_backslash {
            Box::new(rest.split(['/', '\\']))
        } else {
            Box::new(rest.split('/'))
        };
        iter.filter(|s| !s.is_empty() && *s != ".")
            .map(|s| {
                if fold_case {
                    s.to_lowercase()
                } else {
                    s.to_owned()
                }
            })
            .collect()
    };
    if path == "~" {
        return Some(match os {
            Some(TargetOs::Windows) => ParsedRemotePath::TildeWindows(Vec::new()),
            Some(TargetOs::Unix) => ParsedRemotePath::TildeUnix(Vec::new()),
            None => ParsedRemotePath::TildeRoot,
        });
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if os == Some(TargetOs::Windows) {
            return Some(ParsedRemotePath::TildeWindows(normalize_segs(
                rest, true, true,
            )));
        }
        if os == Some(TargetOs::Unix) {
            return Some(ParsedRemotePath::TildeUnix(normalize_segs(
                rest, false, false,
            )));
        }
        // When OS is unknown, a `~/…` path containing backslashes is ambiguous between Windows
        // separators and literal Unix characters, so treat it separately from pure `~/…`.
        if rest.contains('\\') {
            return Some(ParsedRemotePath::TildeWindows(normalize_segs(
                rest, true, false,
            )));
        }
        return Some(ParsedRemotePath::TildeUnix(normalize_segs(
            rest, false, false,
        )));
    }
    if let Some(rest) = path.strip_prefix("~\\") {
        let fold = os == Some(TargetOs::Windows);
        return Some(ParsedRemotePath::TildeWindows(normalize_segs(
            rest, true, fold,
        )));
    }
    if is_windows_unc_path(path) {
        let rest = path.strip_prefix("\\\\")?;
        let mut parts = rest.split(['\\', '/']).filter(|s| !s.is_empty());
        let server = parts.next()?.to_lowercase();
        let share = parts.next()?.to_lowercase();
        let segs = parts.filter(|s| *s != ".").map(str::to_lowercase).collect();
        return Some(ParsedRemotePath::WindowsUnc(server, share, segs));
    }
    if is_windows_drive_path(path) {
        let drive = path.as_bytes()[0].to_ascii_lowercase() as char;
        let segs = normalize_segs(&path[3..], true, true);
        return Some(ParsedRemotePath::WindowsDrive(drive, segs));
    }
    if let Some(rest) = path.strip_prefix('/') {
        return Some(ParsedRemotePath::Unix(normalize_segs(rest, false, false)));
    }
    None
}

/// Cross-platform syntactic containment check for a remote favourite path against the caller's
/// `paths` roots. Fails closed (`false`) whenever the path or root cannot be judged on the same
/// path shape (for example a Windows path against Linux roots, `~\projects\x` against `~/projects`
/// when the peer's OS is unknown, or a remote `~` path against concrete roots).
pub fn remote_path_within_roots(path: &str, roots: &[&str], os: Option<TargetOs>) -> bool {
    let Some(target) = parse_remote_path(path, os) else {
        return false;
    };
    roots.iter().any(|root| {
        let Some(parsed_root) = parse_remote_path(root, os) else {
            return false;
        };
        match (&target, &parsed_root) {
            (ParsedRemotePath::Unix(t), ParsedRemotePath::Unix(r))
            | (ParsedRemotePath::TildeUnix(t), ParsedRemotePath::TildeUnix(r))
            | (ParsedRemotePath::TildeWindows(t), ParsedRemotePath::TildeWindows(r)) => {
                t.starts_with(r)
            }
            (ParsedRemotePath::TildeUnix(_), ParsedRemotePath::TildeRoot)
            | (ParsedRemotePath::TildeRoot, ParsedRemotePath::TildeRoot) => true,
            (ParsedRemotePath::WindowsDrive(td, t), ParsedRemotePath::WindowsDrive(rd, r)) => {
                td == rd && t.starts_with(r)
            }
            (
                ParsedRemotePath::WindowsUnc(ts, tsh, t),
                ParsedRemotePath::WindowsUnc(rs, rsh, r),
            ) => ts == rs && tsh == rsh && t.starts_with(r),
            _ => false,
        }
    })
}

fn validate_label(label: &str) -> Result<(), String> {
    if label.trim().is_empty() {
        return Err("label must not be blank".to_owned());
    }
    if label.chars().count() > MAX_LABEL_CHARS {
        return Err(format!(
            "label exceeds the {MAX_LABEL_CHARS} character limit"
        ));
    }
    if label.chars().any(char::is_control) {
        return Err("label must not contain control characters".to_owned());
    }
    Ok(())
}

fn validate_utc_timestamp(ts: &str) -> Result<(), String> {
    if !ts.ends_with('Z') || ts.contains('[') || ts.contains('+') || ts.contains(' ') {
        return Err(format!(
            "{ts:?} is not a canonical UTC RFC 3339 timestamp ending in Z"
        ));
    }
    ts.parse::<Timestamp>()
        .map_err(|err| format!("{ts:?} is not a valid RFC 3339 timestamp: {err}"))?;
    Ok(())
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
    #![allow(clippy::unwrap_used)]

    use legion_core::Node;

    use super::*;

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            // SplitMix64 for deterministic property tests with zero extra dependencies.
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            usize::try_from(self.next_u64() % (upper as u64)).unwrap()
        }

        fn gen_bool(&mut self) -> bool {
            self.next_u64() & 1 == 1
        }
    }

    fn random_ts(rng: &mut Rng) -> String {
        let base: Timestamp = "2026-11-01T00:00:00.000Z".parse().unwrap();
        let secs = i64::try_from(rng.gen_range(20)).unwrap();
        let millis = i64::try_from(rng.gen_range(4)).unwrap() * 250;
        let ts = base
            .checked_add(jiff::SignedDuration::from_millis(secs * 1000 + millis))
            .unwrap();
        format_timestamp(ts)
    }

    fn random_favorites(rng: &mut Rng) -> FavoritesFile {
        const IDS: [&str; 6] = ["id-1", "id-2", "id-3", "id-4", "id-5", "id-6"];
        const NODES: [&str; 3] = ["tower", "pi", "laptop"];
        const LABELS: [Option<&str>; 4] = [None, Some("Work"), Some("Holiday"), Some("Music")];

        let mut file = FavoritesFile::default();
        for id in IDS {
            match rng.gen_range(4) {
                0 => {} // absent
                1 => {
                    let removed_at = random_ts(rng);
                    let removed_on = NODES[rng.gen_range(NODES.len())].to_owned();
                    file.removed.insert(
                        id.to_owned(),
                        FavoriteTombstone {
                            removed_at,
                            removed_on,
                        },
                    );
                }
                _ => {
                    let added_at = random_ts(rng);
                    let label_at = random_ts(rng);
                    let pinned_at = random_ts(rng);
                    let updated_at = random_ts(rng);
                    file.entries.insert(
                        id.to_owned(),
                        FavoriteRecord {
                            machine: NODES[rng.gen_range(NODES.len())].to_owned(),
                            path: format!("/srv/media/{id}.mp4"),
                            kind: if rng.gen_bool() {
                                FavoriteKind::File
                            } else {
                                FavoriteKind::Dir
                            },
                            label: LABELS[rng.gen_range(LABELS.len())].map(str::to_owned),
                            pinned: rng.gen_bool(),
                            added_at,
                            added_by: "owner".to_owned(),
                            updated_at,
                            updated_on: NODES[rng.gen_range(NODES.len())].to_owned(),
                            label_updated_at: label_at,
                            label_updated_on: NODES[rng.gen_range(NODES.len())].to_owned(),
                            pinned_updated_at: pinned_at,
                            pinned_updated_on: NODES[rng.gen_range(NODES.len())].to_owned(),
                        },
                    );
                }
            }
        }
        file.validate().unwrap();
        file
    }

    #[test]
    fn merge_is_commutative_associative_and_idempotent_property() {
        let mut rng = Rng(0xfeed_face_cafe_beef);
        for case in 0..300 {
            let a = random_favorites(&mut rng);
            let b = random_favorites(&mut rng);
            let c = random_favorites(&mut rng);

            // Commutative: merge(a, b) == merge(b, a)
            let ab = merge_favorites(&a, &b);
            let ba = merge_favorites(&b, &a);
            assert_eq!(ab, ba, "commutativity failed on case {case}");

            // Associative: merge(merge(a, b), c) == merge(a, merge(b, c))
            let ab_c = merge_favorites(&ab, &c);
            let bc = merge_favorites(&b, &c);
            let a_bc = merge_favorites(&a, &bc);
            assert_eq!(ab_c, a_bc, "associativity failed on case {case}");

            // Idempotent: merge(a, a) == a (and on merged results)
            assert_eq!(
                merge_favorites(&a, &a),
                a,
                "idempotence failed on case {case}"
            );
            assert_eq!(
                merge_favorites(&ab_c, &ab_c),
                ab_c,
                "idempotence on merged failed on case {case}"
            );

            // Canonical TOML round-trip preserves equality and validity.
            let encoded = ab_c.to_toml_string();
            let decoded = parse_favorites_bytes(Path::new("favorites.toml"), encoded.as_bytes())
                .expect("merged TOML must parse and validate");
            assert_eq!(decoded, ab_c, "TOML round-trip mismatch on case {case}");
        }
    }

    #[test]
    fn per_field_stamps_preserve_concurrent_label_and_pin_edits() {
        let base = FavoriteRecord {
            machine: "tower".to_owned(),
            path: "/srv/photos".to_owned(),
            kind: FavoriteKind::Dir,
            label: Some("Photos".to_owned()),
            pinned: false,
            added_at: "2026-11-01T10:00:00.000Z".to_owned(),
            added_by: "owner".to_owned(),
            updated_at: "2026-11-01T10:00:00.000Z".to_owned(),
            updated_on: "tower".to_owned(),
            label_updated_at: "2026-11-01T10:00:00.000Z".to_owned(),
            label_updated_on: "tower".to_owned(),
            pinned_updated_at: "2026-11-01T10:00:00.000Z".to_owned(),
            pinned_updated_on: "tower".to_owned(),
        };

        let mut node_a = FavoritesFile::default();
        let mut rec_a = base.clone();
        rec_a.label = Some("Family Photos".to_owned());
        rec_a.label_updated_at = "2026-11-02T12:00:00.000Z".to_owned();
        rec_a.label_updated_on = "tower".to_owned();
        rec_a.updated_at = "2026-11-02T12:00:00.000Z".to_owned();
        rec_a.updated_on = "tower".to_owned();
        node_a.entries.insert("fav1".to_owned(), rec_a);

        let mut node_b = FavoritesFile::default();
        let mut rec_b = base;
        rec_b.pinned = true;
        rec_b.pinned_updated_at = "2026-11-02T12:05:00.000Z".to_owned();
        rec_b.pinned_updated_on = "pi".to_owned();
        rec_b.updated_at = "2026-11-02T12:05:00.000Z".to_owned();
        rec_b.updated_on = "pi".to_owned();
        node_b.entries.insert("fav1".to_owned(), rec_b);

        let merged = merge_favorites(&node_a, &node_b);
        assert_eq!(merged, merge_favorites(&node_b, &node_a));
        let entry = &merged.entries["fav1"];
        assert_eq!(entry.label.as_deref(), Some("Family Photos"));
        assert!(entry.pinned);
    }

    #[test]
    fn tombstones_expire_after_90_days() {
        let newest: Timestamp = "2026-11-25T00:00:00.000Z".parse().unwrap();
        let mut file = FavoritesFile::default();
        // Live anchor entry sets the document's newest stamp to `newest` (independent of wall clock).
        file.entries.insert(
            "anchor".to_owned(),
            sample_record("anchor", &format_timestamp(newest), "tower"),
        );
        // 89 days older than newest: kept
        let kept_ts = newest
            .checked_sub(jiff::SignedDuration::from_hours(89 * 24))
            .unwrap();
        // 90 days + 1 second older than newest: expired
        let expired_ts = newest
            .checked_sub(jiff::SignedDuration::from_secs(90 * 24 * 3600 + 1))
            .unwrap();
        file.removed.insert(
            "recent".to_owned(),
            FavoriteTombstone {
                removed_at: format_timestamp(kept_ts),
                removed_on: "tower".to_owned(),
            },
        );
        file.removed.insert(
            "old".to_owned(),
            FavoriteTombstone {
                removed_at: format_timestamp(expired_ts),
                removed_on: "tower".to_owned(),
            },
        );

        let pruned = prune_expired_tombstones(&mut file);
        assert_eq!(pruned, 1);
        assert!(file.removed.contains_key("recent"));
        assert!(!file.removed.contains_key("old"));
        // Idempotent when called again.
        assert_eq!(prune_expired_tombstones(&mut file), 0);
    }

    #[test]
    fn hostile_peer_inputs_are_rejected() {
        // 1. Oversized file (> 256 KiB).
        let huge = vec![b' '; MAX_FAVORITES_BYTES + 1];
        assert_eq!(
            parse_favorites_bytes(Path::new("favorites.toml"), &huge)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgs
        );

        // 2. Path traversal, control characters, relative paths.
        for bad_path in [
            "/srv/../etc/passwd",
            "relative/path.txt",
            "/srv/good\n[entries.injected]",
            "/srv/nul\0byte",
        ] {
            let mut file = FavoritesFile::default();
            file.entries.insert(
                "bad1".to_owned(),
                FavoriteRecord {
                    machine: "tower".to_owned(),
                    path: bad_path.to_owned(),
                    kind: FavoriteKind::File,
                    label: None,
                    pinned: false,
                    added_at: "2026-11-01T00:00:00.000Z".to_owned(),
                    added_by: "owner".to_owned(),
                    updated_at: "2026-11-01T00:00:00.000Z".to_owned(),
                    updated_on: "tower".to_owned(),
                    label_updated_at: "2026-11-01T00:00:00.000Z".to_owned(),
                    label_updated_on: "tower".to_owned(),
                    pinned_updated_at: "2026-11-01T00:00:00.000Z".to_owned(),
                    pinned_updated_on: "tower".to_owned(),
                },
            );
            assert!(
                file.validate().is_err(),
                "expected rejection for {bad_path:?}"
            );
        }

        // 3. Unknown field in TOML.
        let unknown_field = r#"
version = 1
evil = true
"#;
        assert!(
            parse_favorites_bytes(Path::new("favorites.toml"), unknown_field.as_bytes()).is_err()
        );

        // 4. Non-canonical offset timestamp.
        let bad_ts = r#"
version = 1
[removed.a]
removed_at = "2026-11-01T00:00:00+02:00"
removed_on = "tower"
"#;
        assert!(parse_favorites_bytes(Path::new("favorites.toml"), bad_ts.as_bytes()).is_err());

        // 5. Same id in both entries and removed.
        let both = r#"
version = 1
[entries.dup]
machine = "tower"
path = "/srv/a.txt"
kind = "file"
pinned = false
added_at = "2026-11-01T00:00:00.000Z"
added_by = "owner"
updated_at = "2026-11-01T00:00:00.000Z"
updated_on = "tower"
label_updated_at = "2026-11-01T00:00:00.000Z"
label_updated_on = "tower"
pinned_updated_at = "2026-11-01T00:00:00.000Z"
pinned_updated_on = "tower"

[removed.dup]
removed_at = "2026-11-02T00:00:00.000Z"
removed_on = "tower"
"#;
        assert!(parse_favorites_bytes(Path::new("favorites.toml"), both.as_bytes()).is_err());
    }

    #[tokio::test]
    async fn fav_list_filters_entries_outside_callers_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let allowed = tmp.path().join("allowed");
        let secret = tmp.path().join("secret");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        let allowed_file = allowed.join("clip.mp4");
        let secret_file = secret.join("private.txt");
        std::fs::write(&allowed_file, b"video").unwrap();
        std::fs::write(&secret_file, b"secret").unwrap();

        let paths = Paths::under(tmp.path().join("home"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        std::fs::write(
            paths.config_file("policy.toml"),
            format!(
                r#"
[principals.confined]
role = "confined"

[roles.confined]
allow = ["effect:read", "effect:write"]
paths = [{:?}]
"#,
                allowed.to_string_lossy()
            ),
        )
        .unwrap();

        let mut registry = Registry::new();
        register(&mut registry);
        let node = Node::new(paths, registry);

        // Owner adds one entry inside `allowed` and one inside `secret`.
        let added_allowed = node
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({
                    "path": allowed_file.to_string_lossy(),
                    "pinned": true,
                    "label": "Holiday clip",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(added_allowed["entry"]["category"], json!("video"));
        assert_eq!(added_allowed["entry"]["exists"], json!(true));

        let added_secret = node
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({
                    "path": secret_file.to_string_lossy(),
                }),
            ))
            .await
            .unwrap();
        let secret_id = added_secret["entry"]["id"].as_str().unwrap().to_owned();

        // Owner sees both entries.
        let owner_list = node
            .call(Call::new(Door::Cli, "fav.list", json!({})))
            .await
            .unwrap();
        assert_eq!(owner_list["entries"].as_array().unwrap().len(), 2);

        // Confined principal sees ONLY the entry inside `allowed`.
        let mut list_call = Call::new(Door::Cli, "fav.list", json!({}));
        list_call.as_principal = Some("confined".to_owned());
        let confined_list = node.call(list_call).await.unwrap();
        let entries = confined_list["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["path"],
            json!(allowed_file.to_string_lossy().as_ref())
        );

        // Confined principal cannot add or modify or remove entries outside its `paths`.
        let mut bad_add = Call::new(
            Door::Cli,
            "fav.add",
            json!({ "path": secret_file.to_string_lossy() }),
        );
        bad_add.as_principal = Some("confined".to_owned());
        assert_eq!(
            node.call(bad_add).await.unwrap_err().code,
            ErrorCode::Denied
        );

        let mut bad_set = Call::new(
            Door::Cli,
            "fav.set",
            json!({ "id": secret_id, "pinned": true }),
        );
        bad_set.as_principal = Some("confined".to_owned());
        assert_eq!(
            node.call(bad_set).await.unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    fn sample_record(id: &str, ts: &str, node: &str) -> FavoriteRecord {
        FavoriteRecord {
            machine: node.to_owned(),
            path: format!("/srv/files/{id}.txt"),
            kind: FavoriteKind::File,
            label: None,
            pinned: false,
            added_at: ts.to_owned(),
            added_by: "owner".to_owned(),
            updated_at: ts.to_owned(),
            updated_on: node.to_owned(),
            label_updated_at: ts.to_owned(),
            label_updated_on: node.to_owned(),
            pinned_updated_at: ts.to_owned(),
            pinned_updated_on: node.to_owned(),
        }
    }

    #[test]
    fn sizes_add_up_and_their_bound_is_never_below_the_canonical_size() {
        let texts = [
            "",
            "plain",
            "two words",
            "it's",
            "say \"hi\"",
            "'both\"",
            "back\\slash",
            "a\nb\n",
            "\"\"\"\n'''",
            "\t\r\u{1}\u{7f}",
            "\u{1}\u{2}\u{3}\n\u{4}",
            "\u{e9}\u{65e5}\u{1f600}",
        ];
        let holds = |file: &FavoritesFile| file.toml_len_at_most() >= file.to_toml_string().len();
        assert!(holds(&FavoritesFile::default()));
        let (mut both, mut sum) = (FavoritesFile::default(), 0);
        for text in texts {
            // Twenty of a kind, so that no spare room elsewhere hides one that takes more.
            let mut rec = sample_record("id", text, text);
            rec.path = text.to_owned();
            rec.label = Some(text.to_owned());
            rec.added_by = text.to_owned();
            let tomb = FavoriteTombstone {
                removed_at: text.to_owned(),
                removed_on: text.to_owned(),
            };
            let mut live = FavoritesFile::default();
            let mut removed = FavoritesFile::default();
            for i in 0..20 {
                live.entries.insert(format!("{text}-{i}"), rec.clone());
                removed.removed.insert(format!("{text}+{i}"), tomb.clone());
            }
            assert!(holds(&live), "{text:?}");
            assert!(holds(&removed), "{text:?}");
            both.entries.extend(live.entries.clone());
            both.removed.extend(removed.removed.clone());
            sum += live.tables_toml_len() + removed.tables_toml_len();
            assert_eq!(both.tables_toml_len(), sum, "{text:?}");
        }
    }

    #[test]
    fn merging_two_600_entry_documents_and_many_tombstones_always_succeeds() {
        let mut a = FavoritesFile::default();
        let mut b = FavoritesFile::default();
        for i in 0..600 {
            a.entries.insert(
                format!("a-{i:04}"),
                sample_record(&format!("a-{i:04}"), "2026-11-01T00:00:00.000Z", "tower"),
            );
            b.entries.insert(
                format!("b-{i:04}"),
                sample_record(&format!("b-{i:04}"), "2026-11-01T00:00:01.000Z", "pi"),
            );
        }
        // Add 2600 compact tombstones across the two documents.
        for i in 0..1300 {
            a.removed.insert(
                format!("ra-{i:04}"),
                FavoriteTombstone {
                    removed_at: "2026-11-02T00:00:00.000Z".to_owned(),
                    removed_on: "tower".to_owned(),
                },
            );
            b.removed.insert(
                format!("rb-{i:04}"),
                FavoriteTombstone {
                    removed_at: "2026-11-02T00:00:01.000Z".to_owned(),
                    removed_on: "pi".to_owned(),
                },
            );
        }
        a.validate().unwrap();
        b.validate().unwrap();

        let ab = merge_favorites(&a, &b);
        let ba = merge_favorites(&b, &a);
        assert_eq!(
            ab, ba,
            "merge must remain commutative past 1000 live entries"
        );
        assert_eq!(ab.entries.len(), 1200);
        assert_eq!(ab.removed.len(), 2600);
        ab.validate().unwrap();
        let toml = ab.to_toml_string();
        assert!(toml.len() <= MAX_FAVORITES_BYTES);
        let parsed = parse_favorites_bytes(Path::new("favorites.toml"), toml.as_bytes()).unwrap();
        assert_eq!(parsed, ab);
    }

    #[test]
    fn max_capacity_document_serializes_validates_and_merges_within_byte_limit() {
        // Construct two documents whose merge hits the exact maximum live entries AND maximum
        // compact tombstones simultaneously, proving MAX_FAVORITES_BYTES agrees with both caps.
        let mut a = FavoritesFile::default();
        let mut b = FavoritesFile::default();
        let half_live = MAX_RECEIVED_LIVE_FAVORITES / 2;
        let half_tomb = MAX_RECEIVED_TOMBSTONES / 2;
        for i in 0..half_live {
            let path_a = format!("/srv/media/library/collection-{i:04}/item.mp4");
            let id_a = favorite_id("tower", &path_a);
            let mut rec_a = sample_record(&id_a, "2026-11-01T00:00:00.000Z", "tower");
            rec_a.path = path_a;
            rec_a.label = Some(format!("Tower Item {i:04}"));
            a.entries.insert(id_a, rec_a);

            let path_b = format!("/srv/media/backup/collection-{i:04}/item.mp4");
            let id_b = favorite_id("pi", &path_b);
            let mut rec_b = sample_record(&id_b, "2026-11-01T00:00:01.000Z", "pi");
            rec_b.path = path_b;
            rec_b.label = Some(format!("Pi Item {i:04}"));
            b.entries.insert(id_b, rec_b);
        }
        for i in 0..half_tomb {
            let id_a = favorite_id("tower", &format!("/srv/old/a-{i:04}.txt"));
            a.removed.insert(
                id_a,
                FavoriteTombstone {
                    removed_at: "2026-11-02T00:00:00.000Z".to_owned(),
                    removed_on: "tower".to_owned(),
                },
            );
            let id_b = favorite_id("pi", &format!("/srv/old/b-{i:04}.txt"));
            b.removed.insert(
                id_b,
                FavoriteTombstone {
                    removed_at: "2026-11-02T00:00:01.000Z".to_owned(),
                    removed_on: "pi".to_owned(),
                },
            );
        }
        let merged = merge_favorites(&a, &b);
        assert_eq!(merged.entries.len(), MAX_RECEIVED_LIVE_FAVORITES);
        assert_eq!(merged.removed.len(), MAX_RECEIVED_TOMBSTONES);
        merged.validate().unwrap();
        let encoded = merged.to_toml_string();
        assert!(
            encoded.len() <= MAX_FAVORITES_BYTES,
            "max-capacity document ({} bytes) must fit within MAX_FAVORITES_BYTES ({MAX_FAVORITES_BYTES})",
            encoded.len()
        );
        // Tombstones carry no paths or labels.
        assert!(!encoded.contains("/srv/old/"));
        let decoded = parse_favorites_bytes(Path::new("favorites.toml"), encoded.as_bytes())
            .expect("max-capacity document must parse within MAX_FAVORITES_BYTES");
        assert_eq!(decoded, merged);
    }

    #[tokio::test]
    async fn offline_nodes_starring_same_target_converge_to_single_entry_and_readd_returns_existing()
     {
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let paths_a = Paths::under(tmp_a.path().join("home"));
        let paths_b = Paths::under(tmp_b.path().join("home"));
        for (paths, name) in [(&paths_a, "tower"), (&paths_b, "pi")] {
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            std::fs::write(
                paths.config_file("node.toml"),
                format!("name = \"{name}\"\n"),
            )
            .unwrap();
        }
        let mut reg_a = Registry::new();
        register(&mut reg_a);
        let node_a = Node::new(paths_a.clone(), reg_a);
        let mut reg_b = Registry::new();
        register(&mut reg_b);
        let node_b = Node::new(paths_b.clone(), reg_b);

        // Both nodes star the exact same target while completely offline (even with trailing slash
        // difference on a directory path).
        let add_a = node_a
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "machine": "nas", "path": "/srv/photos/", "label": "Photos A" }),
            ))
            .await
            .unwrap();
        let add_b = node_b
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "machine": "nas", "path": "/srv/photos", "label": "Photos B", "pinned": true }),
            ))
            .await
            .unwrap();
        assert_eq!(
            add_a["entry"]["id"], add_b["entry"]["id"],
            "offline nodes starring the same target must derive the exact same id"
        );
        assert_eq!(
            add_a["entry"]["id"],
            json!(favorite_id("nas", "/srv/photos"))
        );

        let doc_a = load_favorites(&paths_a).unwrap();
        let doc_b = load_favorites(&paths_b).unwrap();
        let merged = merge_favorites(&doc_a, &doc_b);
        assert_eq!(merged, merge_favorites(&doc_b, &doc_a));
        assert_eq!(
            merged.entries.len(),
            1,
            "merging offline stars of the same target must converge to a single entry"
        );

        // Adding the already-starred target again returns the existing entry (`existing: true`).
        let again = node_a
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "machine": "nas", "path": "/srv/photos" }),
            ))
            .await
            .unwrap();
        assert_eq!(again["existing"], json!(true));
        assert_eq!(again["entry"]["id"], add_a["entry"]["id"]);
    }

    #[test]
    fn oversized_received_document_is_refused_whole_and_never_trimmed() {
        let mut huge = FavoritesFile::default();
        // Build enough live entries with long paths to exceed `MAX_FAVORITES_BYTES` (4 MiB) cleanly.
        let long_label = "x".repeat(MAX_LABEL_CHARS);
        for i in 0..1_900 {
            let id = favorite_id("tower", &format!("/srv/archive/big-{i:05}"));
            let mut rec = sample_record(&id, "2026-11-25T00:00:00.000Z", "tower");
            rec.path = format!("/srv/archive/project-{i:05}/{}", "segment/".repeat(260));
            rec.label = Some(long_label.clone());
            huge.entries.insert(id, rec);
        }
        let encoded = huge.to_toml_string();
        assert!(
            encoded.len() > MAX_FAVORITES_BYTES,
            "test fixture must exceed MAX_FAVORITES_BYTES (got {})",
            encoded.len()
        );
        let err = parse_favorites_bytes(Path::new("favorites.toml"), encoded.as_bytes())
            .expect_err("oversized received document must be refused whole");
        assert_eq!(err.code, ErrorCode::InvalidArgs, "{err:?}");
        assert!(
            err.message.contains("byte limit"),
            "error must report the size limit visibly: {err:?}"
        );
    }

    #[test]
    fn lww_register_interleavings_satisfy_semilattice_laws_removal_and_age_rule() {
        // Property test simulating 4 nodes performing random interleavings of add, edit label,
        // edit pin, remove, and merge across 1,000 random trials (plus the exact concurrent
        // remove-at-t=10 vs edit-at-t=20 scenario that previously broke associativity).
        const NODES: [&str; 4] = ["tower", "pi", "nas", "laptop"];
        let ids: Vec<String> = (0..12)
            .map(|i| favorite_id(NODES[i % NODES.len()], &format!("/srv/items/f{i:02}.bin")))
            .collect();
        const LABELS: [Option<&str>; 4] = [None, Some("Alpha"), Some("Beta"), Some("Gamma")];
        let base_ts: Timestamp = "2026-06-01T00:00:00.000Z".parse().unwrap();

        // 1. Concrete regression: node A re-adds X at t=20 after node B's removal at t=10,
        //    merged with node C holding unrelated entries. Both merge orders must match identically
        //    and keep X live (since t=20 > t=10).
        let x_id = favorite_id("tower", "/srv/files/X.txt");
        let y_id = favorite_id("nas", "/srv/files/Y.txt");
        let a_live = {
            let mut f = FavoritesFile::default();
            let mut rec = sample_record("X", "2026-11-01T00:00:20.000Z", "tower");
            rec.label = Some("Edited".to_owned());
            rec.label_updated_at = "2026-11-01T00:00:20.000Z".to_owned();
            rec.pinned = true;
            rec.pinned_updated_at = "2026-11-01T00:00:15.000Z".to_owned();
            f.entries.insert(x_id.clone(), rec);
            f
        };
        let b_removed = {
            let mut f = FavoritesFile::default();
            f.removed.insert(
                x_id.clone(),
                FavoriteTombstone {
                    removed_at: "2026-11-01T00:00:10.000Z".to_owned(),
                    removed_on: "pi".to_owned(),
                },
            );
            f
        };
        let c_other = {
            let mut f = FavoritesFile::default();
            f.entries
                .insert(y_id, sample_record("Y", "2026-11-01T00:00:15.000Z", "nas"));
            f
        };
        let left = merge_favorites(&merge_favorites(&a_live, &b_removed), &c_other);
        let right = merge_favorites(&a_live, &merge_favorites(&b_removed, &c_other));
        assert_eq!(left, right);
        assert!(left.entries.contains_key(&x_id));
        assert!(!left.removed.contains_key(&x_id));
        assert_eq!(left.entries[&x_id].label.as_deref(), Some("Edited"));
        assert!(left.entries[&x_id].pinned);

        // 2. Concrete associative check with compact 2-field tombstones: A has an older
        //    incarnation (`added_at=5, pinned=true@15`), B removes at `t=10` (compact tombstone,
        //    zero embedded fields), and C re-adds at `t=20` (`pinned=false@1`). Both merge orders
        //    MUST agree identically (`c_new` wins as the newest incarnation).
        let a_old = {
            let mut f = FavoritesFile::default();
            let mut rec = sample_record("X", "2026-11-01T00:00:05.000Z", "tower");
            rec.pinned = true;
            rec.pinned_updated_at = "2026-11-01T00:00:15.000Z".to_owned();
            rec.pinned_updated_on = "tower".to_owned();
            f.entries.insert(x_id.clone(), rec);
            f
        };
        let c_new = {
            let mut f = FavoritesFile::default();
            let mut rec = sample_record("X", "2026-11-01T00:00:20.000Z", "nas");
            rec.pinned = false;
            rec.pinned_updated_at = "2026-11-01T00:00:01.000Z".to_owned();
            rec.pinned_updated_on = "nas".to_owned();
            f.entries.insert(x_id.clone(), rec);
            f
        };
        let assoc_l = merge_favorites(&merge_favorites(&a_old, &b_removed), &c_new);
        let assoc_r = merge_favorites(&a_old, &merge_favorites(&b_removed, &c_new));
        assert_eq!(assoc_l, assoc_r);
        assert!(!assoc_l.entries[&x_id].pinned);

        // 3. Random multi-node interleavings of add, edit label, edit pin, remove, and merge
        //    spanning > 120 days so the 90-day document-relative age rule is also exercised.
        let mut rng = Rng(0x1234_5678_9abc_def0);
        let mut age_pruned_total = 0usize;
        for trial in 0..1_000 {
            let mut docs = [
                FavoritesFile::default(),
                FavoritesFile::default(),
                FavoritesFile::default(),
                FavoritesFile::default(),
            ];
            let mut max_add_nanos: HashMap<&str, i128> = HashMap::new();
            let mut max_remove_nanos: HashMap<&str, i128> = HashMap::new();

            // Each trial runs 24 operations across 4 nodes with timestamps spanning 0..140 days.
            let mut sec_cursor = 0i64;
            for _step in 0..24 {
                let node_idx = rng.gen_range(NODES.len());
                let node = NODES[node_idx];
                let id = ids[rng.gen_range(ids.len())].as_str();
                sec_cursor += i64::try_from(rng.gen_range(14)).unwrap() * 86_400
                    + 1
                    + i64::try_from(rng.gen_range(60)).unwrap();
                let ts = base_ts
                    .checked_add(jiff::SignedDuration::from_secs(sec_cursor))
                    .unwrap();
                let ts_str = format_timestamp(ts);
                let ts_nanos = ts.as_nanosecond();

                match rng.gen_range(5) {
                    0 => {
                        // add (new incarnation)
                        let rec = sample_record(id, &ts_str, node);
                        docs[node_idx].removed.remove(id);
                        docs[node_idx].entries.insert(id.to_owned(), rec);
                        max_add_nanos
                            .entry(id)
                            .and_modify(|m| *m = (*m).max(ts_nanos))
                            .or_insert(ts_nanos);
                    }
                    1 => {
                        // edit label (preserves incarnation `added_at`)
                        if let Some(rec) = docs[node_idx].entries.get_mut(id) {
                            let prev = rec.updated_at.parse::<Timestamp>().unwrap().as_nanosecond();
                            if ts_nanos > prev {
                                rec.label = LABELS[rng.gen_range(LABELS.len())].map(str::to_owned);
                                rec.label_updated_at = ts_str.clone();
                                rec.label_updated_on = node.to_owned();
                                rec.updated_at = ts_str;
                                rec.updated_on = node.to_owned();
                            }
                        }
                    }
                    2 => {
                        // edit pinned (preserves incarnation `added_at`)
                        if let Some(rec) = docs[node_idx].entries.get_mut(id) {
                            let prev = rec.updated_at.parse::<Timestamp>().unwrap().as_nanosecond();
                            if ts_nanos > prev {
                                rec.pinned = rng.gen_bool();
                                rec.pinned_updated_at = ts_str.clone();
                                rec.pinned_updated_on = node.to_owned();
                                rec.updated_at = ts_str;
                                rec.updated_on = node.to_owned();
                            }
                        }
                    }
                    3 => {
                        // remove (compact 2-field tombstone)
                        docs[node_idx].entries.remove(id);
                        docs[node_idx].removed.insert(
                            id.to_owned(),
                            FavoriteTombstone {
                                removed_at: ts_str,
                                removed_on: node.to_owned(),
                            },
                        );
                        max_remove_nanos
                            .entry(id)
                            .and_modify(|m| *m = (*m).max(ts_nanos))
                            .or_insert(ts_nanos);
                    }
                    _ => {
                        // pairwise sync between two nodes
                        let peer = rng.gen_range(NODES.len());
                        let m = merge_favorites(&docs[node_idx], &docs[peer]);
                        docs[node_idx] = m.clone();
                        docs[peer] = m;
                    }
                }
            }

            // Check commutativity, associativity, and idempotence on `(docs[0], docs[1], docs[2])`.
            let (a, b, c) = (&docs[0], &docs[1], &docs[2]);
            let ab = merge_favorites(a, b);
            let ba = merge_favorites(b, a);
            assert_eq!(ab, ba, "commutativity failed on trial {trial}");

            let ab_c = merge_favorites(&ab, c);
            let bc = merge_favorites(b, c);
            let a_bc = merge_favorites(a, &bc);
            assert_eq!(ab_c, a_bc, "associativity failed on trial {trial}");
            assert_eq!(
                merge_favorites(&ab_c, &ab_c),
                ab_c,
                "idempotence failed on trial {trial}"
            );

            // Merge all 4 nodes in two completely different orders -> must converge identically.
            let all_fwd = merge_favorites(&ab_c, &docs[3]);
            let all_rev = merge_favorites(
                &merge_favorites(&docs[3], &docs[2]),
                &merge_favorites(&docs[1], &docs[0]),
            );
            assert_eq!(
                all_fwd, all_rev,
                "4-node convergence failed on trial {trial}"
            );

            // Law: any removal strictly newer than every `add` of that id is NEVER undone.
            for (id, &rem_nanos) in &max_remove_nanos {
                let newest_add = max_add_nanos.get(id).copied().unwrap_or(i128::MIN);
                if rem_nanos > newest_add {
                    assert!(
                        !all_fwd.entries.contains_key(*id) && all_fwd.removed.contains_key(*id),
                        "removal newer than every add was undone for {id} on trial {trial}"
                    );
                }
            }

            // Age pruning: identical on two nodes regardless of wall clock because it compares
            // against the document's own newest stamp.
            let mut p1 = all_fwd.clone();
            let mut p2 = all_rev.clone();
            let n1 = prune_expired_tombstones(&mut p1);
            let n2 = prune_expired_tombstones(&mut p2);
            assert_eq!(n1, n2);
            assert_eq!(p1, p2);
            assert_eq!(prune_expired_tombstones(&mut p1), 0);
            age_pruned_total += n1;
        }
        assert!(
            age_pruned_total > 100,
            "property test must exercise 90-day document-relative tombstone expiry (pruned {age_pruned_total})"
        );
    }

    #[test]
    fn cross_platform_favorite_path_validation_and_visibility_work_on_every_os() {
        // Known Unix peer: accepts Unix `/...` and `~/...`, refuses Windows drive/UNC & relative.
        assert!(validate_path_for_os("/srv/films", Some(TargetOs::Unix)).is_ok());
        assert!(validate_path_for_os("~/films", Some(TargetOs::Unix)).is_ok());
        assert!(validate_path_for_os(r"C:\Users\me\Videos", Some(TargetOs::Unix)).is_err());
        assert!(validate_path_for_os(r"\\nas\media\clip.mp4", Some(TargetOs::Unix)).is_err());

        // Known Windows peer: accepts drive (either separator), UNC, `~/...`, `~\...`; refuses
        // bare Unix `/...`, relative, `..`, ADS `:`, and reserved names.
        assert!(validate_path_for_os(r"C:\Users\me\Videos", Some(TargetOs::Windows)).is_ok());
        assert!(validate_path_for_os("C:/Users/me/Videos", Some(TargetOs::Windows)).is_ok());
        assert!(validate_path_for_os(r"\\nas\media\clip.mp4", Some(TargetOs::Windows)).is_ok());
        assert!(validate_path_for_os("~/Videos", Some(TargetOs::Windows)).is_ok());
        assert!(validate_path_for_os(r"~\Videos", Some(TargetOs::Windows)).is_ok());
        assert!(validate_path_for_os("/srv/films", Some(TargetOs::Windows)).is_err());
        assert!(validate_path_for_os(r"C:\Users\me\file:stream", Some(TargetOs::Windows)).is_err());

        // Unknown remote OS: accepts absolute forms Legion understands, refuses relative,
        // `..`, control chars, over-long paths, AND Windows hazards (device/verbatim paths,
        // reserved device names, ADS stream syntax, trailing dots/spaces on Windows paths).
        assert!(validate_path_for_os("/srv/films", None).is_ok());
        assert!(validate_path_for_os("~/films", None).is_ok());
        assert!(validate_path_for_os(r"C:\Users\me\Videos", None).is_ok());
        assert!(validate_path_for_os("C:/Users/me/Videos", None).is_ok());
        assert!(validate_path_for_os(r"\\nas\media\clip.mp4", None).is_ok());
        assert!(validate_path_for_os("relative/path.txt", None).is_err());
        assert!(validate_path_for_os("/srv/../etc/passwd", None).is_err());
        assert!(validate_path_for_os("/srv/bad\nline", None).is_err());
        assert!(validate_path_for_os(&format!("/{}", "a".repeat(MAX_PATH_BYTES)), None).is_err());
        assert!(validate_path_for_os(r"\\?\C:\Users\me\x", None).is_err());
        assert!(validate_path_for_os(r"\\.\COM1", None).is_err());
        assert!(validate_path_for_os(r"C:\con\x", None).is_err());
        assert!(validate_path_for_os(r"C:\a\b.", None).is_err());
        assert!(validate_path_for_os(r"C:\a:stream", None).is_err());
        assert!(validate_path_for_os("/srv/NUL/x", None).is_err());
        assert!(validate_path_for_os("/srv/file:stream", None).is_err());

        // Cross-platform `fav.list` root filtering: matches matching path shapes and fails closed
        // whenever a path cannot be judged against the caller's roots.
        assert!(remote_path_within_roots(
            "/srv/films/holiday.mp4",
            &["/srv/films"],
            Some(TargetOs::Unix)
        ));
        assert!(!remote_path_within_roots(
            "/srv/films2/holiday.mp4",
            &["/srv/films"],
            Some(TargetOs::Unix)
        ));
        assert!(remote_path_within_roots(
            r"C:\Users\me\Videos\clip.mp4",
            &[r"c:/users/me/videos"],
            Some(TargetOs::Windows)
        ));
        assert!(remote_path_within_roots(
            r"\\NAS\Media\2026\clip.mp4",
            &[r"\\nas\media"],
            Some(TargetOs::Windows)
        ));
        // When OS is unknown, `~\projects\x` must NOT be treated as inside `~/projects`.
        assert!(!remote_path_within_roots(
            r"~\projects\x",
            &["~/projects"],
            None
        ));
        assert!(!remote_path_within_roots(
            r"~\projects\x",
            &["~/projects"],
            Some(TargetOs::Unix)
        ));
        assert!(remote_path_within_roots(
            r"~\projects\x",
            &["~/projects"],
            Some(TargetOs::Windows)
        ));
        assert!(remote_path_within_roots(
            "~/projects/x",
            &["~/projects"],
            None
        ));
        // Mismatched OS or remote `~` against concrete root MUST fail closed (hidden).
        assert!(!remote_path_within_roots(
            r"C:\Users\me\Videos\clip.mp4",
            &["/srv/films"],
            Some(TargetOs::Windows)
        ));
        assert!(!remote_path_within_roots(
            "/srv/films/clip.mp4",
            &[r"C:\Users\me\Videos"],
            Some(TargetOs::Unix)
        ));
        assert!(!remote_path_within_roots(
            "~/films/clip.mp4",
            &["/srv/films"],
            Some(TargetOs::Unix)
        ));
    }

    #[tokio::test]
    async fn fav_add_accepts_foreign_os_paths_verbatim_for_remote_peers() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path().join("home"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        std::fs::write(
            paths.config_file("fleet.toml"),
            r#"
[machines.linux_peer]
os = "unix"
connector = "ssh"
target = "linux_peer"

[machines.win_peer]
os = "windows"
connector = "ssh"
target = "win_peer"

[machines.unknown_peer]
connector = "ssh"
target = "unknown_peer"
"#,
        )
        .unwrap();

        let mut registry = Registry::new();
        register(&mut registry);
        let node = Node::new(paths.clone(), registry);

        // Regardless of whether this test runs on Linux, macOS, or Windows:
        // - Adding `/srv/films/` on a Linux peer succeeds and stores the path verbatim.
        let unix_add = node
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "machine": "linux_peer", "path": "/srv/films/" }),
            ))
            .await
            .unwrap();
        assert_eq!(unix_add["entry"]["path"], json!("/srv/films/"));
        assert_eq!(unix_add["entry"]["kind"], json!("dir"));

        // - Adding `C:\Users\me\Videos` and a UNC path on a Windows peer succeeds verbatim.
        let win_add = node
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "machine": "win_peer", "path": r"C:\Users\me\Videos" }),
            ))
            .await
            .unwrap();
        assert_eq!(win_add["entry"]["path"], json!(r"C:\Users\me\Videos"));

        let unc_add = node
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "machine": "win_peer", "path": r"\\nas\media\clip.mp4" }),
            ))
            .await
            .unwrap();
        assert_eq!(unc_add["entry"]["path"], json!(r"\\nas\media\clip.mp4"));

        // - Adding a bare Unix path on a known Windows peer is refused.
        let bad_win = node
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "machine": "win_peer", "path": "/srv/films" }),
            ))
            .await
            .unwrap_err();
        assert_eq!(bad_win.code, ErrorCode::InvalidArgs);

        // - Adding either Unix or Windows paths on an unknown-OS peer succeeds.
        for path in ["/srv/unknown", r"D:\Archive\notes.txt"] {
            let res = node
                .call(Call::new(
                    Door::Cli,
                    "fav.add",
                    json!({ "machine": "unknown_peer", "path": path }),
                ))
                .await
                .unwrap();
            assert_eq!(res["entry"]["path"], json!(path));
        }
    }

    #[test]
    fn future_stamped_entries_and_tombstones_are_skipped_individually_with_warnings() {
        // Relative to the build-time floor, which the check uses when it is later than `now`;
        // fixed dates would turn into the past once the binary is built after them.
        let fixed: Timestamp = "2026-11-25T12:00:00.000Z".parse().unwrap();
        let now = fixed.max(build_time_floor());
        let valid_ts =
            format_timestamp(now.checked_add(jiff::SignedDuration::from_mins(5)).unwrap());
        let future_ts = format_timestamp(
            now.checked_add(jiff::SignedDuration::from_hours(60))
                .unwrap(),
        ); // > 24h in future
        let (valid_ts, future_ts) = (valid_ts.as_str(), future_ts.as_str());

        let mut incoming = FavoritesFile::default();
        incoming.entries.insert(
            "good-live".to_owned(),
            sample_record("good", valid_ts, "pi"),
        );
        incoming.entries.insert(
            "future-live".to_owned(),
            sample_record("future", future_ts, "pi"),
        );
        incoming.removed.insert(
            "good-tomb".to_owned(),
            FavoriteTombstone {
                removed_at: valid_ts.to_owned(),
                removed_on: "pi".to_owned(),
            },
        );
        incoming.removed.insert(
            "future-tomb".to_owned(),
            FavoriteTombstone {
                removed_at: future_ts.to_owned(),
                removed_on: "pi".to_owned(),
            },
        );

        let (accepted, warnings) = sanitize_received_favorites(&incoming, now);
        assert!(accepted.entries.contains_key("good-live"));
        assert!(!accepted.entries.contains_key("future-live"));
        assert!(accepted.removed.contains_key("good-tomb"));
        assert!(!accepted.removed.contains_key("future-tomb"));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("future-live")));
        assert!(warnings.iter().any(|w| w.contains("future-tomb")));
    }

    #[test]
    fn unset_clock_uses_build_time_floor_and_advances_past_previous_stamp() {
        let floor = build_time_floor();
        assert!(
            floor.as_second() >= 1_735_689_600,
            "build floor should be >= 2025-01-01"
        );
        // Simulated 1970-01-01 unset clock -> clamped up to build_floor.
        let epoch_now = Timestamp::UNIX_EPOCH;
        let stamped = effective_stamp(epoch_now, None, floor);
        assert_eq!(stamped, floor);

        // If an existing entry is already newer than build_floor, advance by +1 ms.
        let newer = floor
            .checked_add(jiff::SignedDuration::from_hours(48))
            .unwrap();
        let newer_str = format_timestamp(newer);
        let next = effective_stamp(epoch_now, Some(&newer_str), floor);
        assert!(next > newer);
    }

    #[tokio::test]
    async fn local_fav_add_caps_at_1000_with_clear_message_and_fav_remove_keeps_tombstones() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path().join("home"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();

        // Seed 1000 live entries and 2100 recent tombstones directly on disk.
        let now_str = format_timestamp(Timestamp::now().max(build_time_floor()));
        let mut seed = FavoritesFile::default();
        for i in 0..MAX_LOCAL_LIVE_FAVORITES {
            seed.entries.insert(
                format!("live-{i:04}"),
                sample_record(&format!("live-{i:04}"), &now_str, "tower"),
            );
        }
        for i in 0..2100 {
            seed.removed.insert(
                format!("tomb-{i:04}"),
                FavoriteTombstone {
                    removed_at: now_str.clone(),
                    removed_on: "tower".to_owned(),
                },
            );
        }
        std::fs::write(
            paths.config_file(FavoritesFile::FILE),
            seed.to_toml_string(),
        )
        .unwrap();

        let mut registry = Registry::new();
        register(&mut registry);
        let node = Node::new(paths.clone(), registry);

        // Adding a 1001st favourite locally fails with a plain message telling the user to remove some.
        let overflow_path = tmp.path().join("one-too-many.txt");
        let err = node
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "path": overflow_path.to_string_lossy() }),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Failed, "{err:?}");
        assert!(
            err.message.contains("Remove some"),
            "expected plain removal guidance: {err:?}"
        );

        // Removing one favourite succeeds and NEVER drops any of the 2100 existing tombstones.
        let removed = node
            .call(Call::new(
                Door::Cli,
                "fav.remove",
                json!({ "id": "live-0000" }),
            ))
            .await
            .unwrap();
        assert_eq!(removed["removed"], json!(true));
        let after = load_favorites(&paths).unwrap();
        assert_eq!(after.entries.len(), MAX_LOCAL_LIVE_FAVORITES - 1);
        assert_eq!(after.removed.len(), 2101);
    }

    struct ManualClockState {
        now: Duration,
        waiters: Vec<(Duration, tokio::sync::oneshot::Sender<()>)>,
    }

    struct ManualPushClock {
        state: StdMutex<ManualClockState>,
        waiter_added: tokio::sync::Notify,
    }

    impl ManualPushClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: StdMutex::new(ManualClockState {
                    now: Duration::ZERO,
                    waiters: Vec::new(),
                }),
                waiter_added: tokio::sync::Notify::new(),
            })
        }

        fn advance(&self, delta: Duration) {
            let ready = {
                let mut guard = self.state.lock().unwrap();
                guard.now += delta;
                let now = guard.now;
                let mut remaining = Vec::new();
                let mut ready = Vec::new();
                for (deadline, tx) in guard.waiters.drain(..) {
                    if deadline <= now {
                        ready.push(tx);
                    } else {
                        remaining.push((deadline, tx));
                    }
                }
                guard.waiters = remaining;
                ready
            };
            for tx in ready {
                let _ = tx.send(());
            }
        }

        fn pending_waiters(&self) -> usize {
            self.state.lock().unwrap().waiters.len()
        }

        async fn wait_for_waiter(&self) {
            loop {
                let notified = self.waiter_added.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.pending_waiters() > 0 {
                    return;
                }
                notified.await;
            }
        }
    }

    impl PushClock for ManualPushClock {
        fn now(&self) -> Duration {
            self.state.lock().unwrap().now
        }

        fn sleep_until(&self, deadline: Duration) -> legion_core::BoxFuture<'static, ()> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            {
                let mut guard = self.state.lock().unwrap();
                if deadline <= guard.now {
                    return Box::pin(async {});
                }
                guard.waiters.push((deadline, tx));
            }
            self.waiter_added.notify_waiters();
            Box::pin(async move {
                let _ = rx.await;
            })
        }
    }

    /// Installs a custom [`PushCoalescer`] for `state_dir` and removes it on drop so repeated
    /// test loops do not accumulate entries in the process-wide coalescer map.
    struct TestCoalescerGuard {
        state_dir: PathBuf,
        coalescer: Arc<PushCoalescer>,
    }

    impl TestCoalescerGuard {
        fn install(state_dir: &Path, clock: Arc<dyn PushClock>) -> Self {
            let coalescer = Arc::new(PushCoalescer::with_clock(clock));
            coalescer_map()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(state_dir.to_path_buf(), Arc::clone(&coalescer));
            Self {
                state_dir: state_dir.to_path_buf(),
                coalescer,
            }
        }
    }

    impl Drop for TestCoalescerGuard {
        fn drop(&mut self) {
            coalescer_map()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.state_dir);
        }
    }

    struct CountingSyncTool {
        spec: legion_core::proto::ToolSpec,
        count: Arc<std::sync::atomic::AtomicUsize>,
        entered: Option<Arc<tokio::sync::Notify>>,
        gate: Option<Arc<tokio::sync::Notify>>,
        gate_limit: usize,
    }

    impl legion_core::Tool for CountingSyncTool {
        fn spec(&self) -> &legion_core::proto::ToolSpec {
            &self.spec
        }

        fn call<'a>(
            &'a self,
            _ctx: &'a Ctx,
            _args: Value,
        ) -> legion_core::BoxFuture<'a, Result<Value, ToolError>> {
            use std::sync::atomic::Ordering;
            let count = Arc::clone(&self.count);
            let entered = self.entered.clone();
            let gate = self.gate.clone();
            let gate_limit = self.gate_limit;
            Box::pin(async move {
                let call_no = count.fetch_add(1, Ordering::SeqCst) + 1;
                if call_no <= gate_limit
                    && let Some(g) = gate
                {
                    let wait = g.notified();
                    if let Some(e) = entered {
                        e.notify_one();
                    }
                    wait.await;
                } else if let Some(e) = entered {
                    e.notify_one();
                }
                Ok(json!({
                    "results": {
                        "pi": {
                            "favorites.toml": { "status": "pushed" }
                        }
                    }
                }))
            })
        }
    }

    fn setup_coalesce_node(
        tmp: &tempfile::TempDir,
        count: Arc<std::sync::atomic::AtomicUsize>,
        entered: Option<Arc<tokio::sync::Notify>>,
        gate: Option<Arc<tokio::sync::Notify>>,
        gate_limit: usize,
    ) -> (Paths, Node) {
        let paths = Paths::under(tmp.path().join("home"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        std::fs::write(
            paths.config_file("fleet.toml"),
            "[machines.pi]\nconnector = \"ssh\"\ntarget = \"pi\"\n",
        )
        .unwrap();
        let mut registry = Registry::new();
        register(&mut registry);
        registry.add(CountingSyncTool {
            spec: legion_core::proto::ToolSpec {
                name: "fleet.sync".to_owned(),
                description: "counting test stub".to_owned(),
                effect: Effect::Admin,
                input_schema: legion_core::input_schema::<Value>(),
            },
            count,
            entered,
            gate,
            gate_limit,
        });
        let node = Node::new(paths.clone(), registry);
        (paths, node)
    }

    #[tokio::test]
    async fn favourite_push_coalescing_with_manual_clock() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Burst inside one window -> exactly 2 pushes (1 immediate + 1 trailing).
        {
            let tmp = tempfile::tempdir().unwrap();
            let push_count = Arc::new(AtomicUsize::new(0));
            let (paths, node) = setup_coalesce_node(&tmp, Arc::clone(&push_count), None, None, 0);
            let clock = ManualPushClock::new();
            let guard = TestCoalescerGuard::install(paths.state_dir(), clock.clone());

            for i in 0..10 {
                if i > 0 {
                    clock.advance(Duration::from_millis(50));
                }
                let p = tmp.path().join("w1").join(format!("file-{i}.txt"));
                node.call(Call::new(
                    Door::Cli,
                    "fav.add",
                    json!({ "path": p.to_string_lossy() }),
                ))
                .await
                .unwrap();
            }
            // Clock is at 450 ms (< 500 ms window): only the first immediate push has run.
            clock.wait_for_waiter().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 1);

            // Still 1 ms before window end -> trailing push has not fired yet.
            clock.advance(Duration::from_millis(49));
            tokio::task::yield_now().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 1);

            // Crossing 500 ms fires the single coalesced trailing push.
            clock.advance(Duration::from_millis(1));
            guard.coalescer.wait_settled().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 2);
            assert_eq!(clock.pending_waiters(), 0);
            assert_eq!(load_favorites(&paths).unwrap().entries.len(), 10);
        }

        // 2. Burst spanning two cooldown windows -> exactly 3 pushes.
        {
            let tmp = tempfile::tempdir().unwrap();
            let push_count = Arc::new(AtomicUsize::new(0));
            let (paths, node) = setup_coalesce_node(&tmp, Arc::clone(&push_count), None, None, 0);
            let clock = ManualPushClock::new();
            let guard = TestCoalescerGuard::install(paths.state_dir(), clock.clone());

            // Window 1: edit 0 fires immediately at t=0, edits 1..5 coalesce to t=500ms.
            for i in 0..5 {
                if i > 0 {
                    clock.advance(Duration::from_millis(80));
                }
                let p = tmp.path().join("w2").join(format!("a-{i}.txt"));
                node.call(Call::new(
                    Door::Cli,
                    "fav.add",
                    json!({ "path": p.to_string_lossy() }),
                ))
                .await
                .unwrap();
            }
            clock.wait_for_waiter().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 1);
            clock.advance(Duration::from_millis(180)); // t = 500ms
            guard.coalescer.wait_settled().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 2);

            // Window 2: edits 5..9 arrive at t=600ms..840ms (within second cooldown [500, 1000)).
            for i in 5..9 {
                clock.advance(Duration::from_millis(80));
                let p = tmp.path().join("w2").join(format!("b-{i}.txt"));
                node.call(Call::new(
                    Door::Cli,
                    "fav.add",
                    json!({ "path": p.to_string_lossy() }),
                ))
                .await
                .unwrap();
            }
            clock.wait_for_waiter().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 2);
            clock.advance(Duration::from_millis(180)); // t = 1000ms
            guard.coalescer.wait_settled().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 3);
            assert_eq!(clock.pending_waiters(), 0);
            assert_eq!(load_favorites(&paths).unwrap().entries.len(), 9);
        }

        // 3. Edits arriving while a push is in flight (both initial push and trailing push).
        {
            let tmp = tempfile::tempdir().unwrap();
            let push_count = Arc::new(AtomicUsize::new(0));
            let entered = Arc::new(tokio::sync::Notify::new());
            let gate = Arc::new(tokio::sync::Notify::new());
            let (paths, node) = setup_coalesce_node(
                &tmp,
                Arc::clone(&push_count),
                Some(Arc::clone(&entered)),
                Some(Arc::clone(&gate)),
                2,
            );
            let clock = ManualPushClock::new();
            let guard = TestCoalescerGuard::install(paths.state_dir(), clock.clone());

            // Start edit 0 and hold Push #1 in flight.
            let node_first = node.clone();
            let p0 = tmp.path().join("inflight").join("f-0.txt");
            let first_entered = entered.notified();
            let first_task = tokio::spawn(async move {
                node_first
                    .call(Call::new(
                        Door::Cli,
                        "fav.add",
                        json!({ "path": p0.to_string_lossy() }),
                    ))
                    .await
                    .unwrap()
            });
            first_entered.await;
            assert_eq!(push_count.load(Ordering::SeqCst), 1);

            // Fire edits 1..4 while Push #1 is blocked in flight: they return immediately and
            // arm no timer until Push #1 completes.
            for i in 1..4 {
                let p = tmp.path().join("inflight").join(format!("f-{i}.txt"));
                let out = node
                    .call(Call::new(
                        Door::Cli,
                        "fav.add",
                        json!({ "path": p.to_string_lossy() }),
                    ))
                    .await
                    .unwrap();
                assert!(
                    out.get("fleet").is_none(),
                    "coalesced fav.add should omit fleet outcomes: {out}"
                );
            }
            assert_eq!(push_count.load(Ordering::SeqCst), 1);
            assert_eq!(clock.pending_waiters(), 0);

            // Release Push #1: trailing timer is armed for FAV_PUSH_MIN_INTERVAL (500ms).
            gate.notify_one();
            first_task.await.unwrap();
            clock.wait_for_waiter().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 1);

            clock.advance(Duration::from_millis(499));
            tokio::task::yield_now().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 1);

            // Crossing 500ms starts Push #2, which also blocks in flight.
            let second_entered = entered.notified();
            clock.advance(Duration::from_millis(1));
            second_entered.await;
            assert_eq!(push_count.load(Ordering::SeqCst), 2);

            // Edit 4 arrives while trailing Push #2 is in flight.
            let p4 = tmp.path().join("inflight").join("f-4.txt");
            node.call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "path": p4.to_string_lossy() }),
            ))
            .await
            .unwrap();
            assert_eq!(push_count.load(Ordering::SeqCst), 2);

            // Release Push #2: another 500ms cooldown timer is armed for Push #3.
            gate.notify_one();
            clock.wait_for_waiter().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 2);
            clock.advance(FAV_PUSH_MIN_INTERVAL);
            guard.coalescer.wait_settled().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 3);
            assert_eq!(clock.pending_waiters(), 0);
            assert_eq!(load_favorites(&paths).unwrap().entries.len(), 5);
        }

        // 4. Quiet period: no spurious pushes while idle, and a later edit pushes immediately.
        {
            let tmp = tempfile::tempdir().unwrap();
            let push_count = Arc::new(AtomicUsize::new(0));
            let (paths, node) = setup_coalesce_node(&tmp, Arc::clone(&push_count), None, None, 0);
            let clock = ManualPushClock::new();
            let guard = TestCoalescerGuard::install(paths.state_dir(), clock.clone());

            let p0 = tmp.path().join("quiet").join("first.txt");
            let r0 = node
                .call(Call::new(
                    Door::Cli,
                    "fav.add",
                    json!({ "path": p0.to_string_lossy() }),
                ))
                .await
                .unwrap();
            assert_eq!(r0["fleet"]["pi"]["status"], "synced");
            guard.coalescer.wait_settled().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 1);
            assert_eq!(clock.pending_waiters(), 0);

            // Advance well past cooldown during a quiet period -> zero additional pushes.
            clock.advance(Duration::from_secs(10));
            tokio::task::yield_now().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 1);

            // Next edit after the quiet period runs immediately with no trailing timer.
            let p1 = tmp.path().join("quiet").join("second.txt");
            let r1 = node
                .call(Call::new(
                    Door::Cli,
                    "fav.add",
                    json!({ "path": p1.to_string_lossy() }),
                ))
                .await
                .unwrap();
            assert_eq!(r1["fleet"]["pi"]["status"], "synced");
            guard.coalescer.wait_settled().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 2);
            assert_eq!(clock.pending_waiters(), 0);
            clock.advance(Duration::from_secs(10));
            tokio::task::yield_now().await;
            assert_eq!(push_count.load(Ordering::SeqCst), 2);
        }
    }

    #[tokio::test]
    async fn rapid_burst_of_favourite_edits_coalesces_pushes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Single real-time smoke test exercising `RealPushClock` and `FAV_PUSH_MIN_INTERVAL`
        // end-to-end. Holding Push #1 in flight via a gate guarantees all 9 follow-up edits
        // coalesce regardless of host CPU/disk load, and the settle timeout is 30x the 500 ms
        // coalescing window.
        let tmp = tempfile::tempdir().unwrap();
        let push_count = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Notify::new());
        let (paths, node) = setup_coalesce_node(
            &tmp,
            Arc::clone(&push_count),
            Some(Arc::clone(&entered)),
            Some(Arc::clone(&gate)),
            1,
        );
        let guard = TestCoalescerGuard::install(paths.state_dir(), Arc::new(RealPushClock::new()));

        let first_entered = entered.notified();
        let first_node = node.clone();
        let first_path = tmp.path().join("burst").join("file-0.txt");
        let first_task = tokio::spawn(async move {
            first_node
                .call(Call::new(
                    Door::Cli,
                    "fav.add",
                    json!({ "path": first_path.to_string_lossy() }),
                ))
                .await
                .unwrap()
        });
        first_entered.await;

        for i in 1..10 {
            let burst_path = tmp.path().join("burst").join(format!("file-{i}.txt"));
            node.call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "path": burst_path.to_string_lossy() }),
            ))
            .await
            .unwrap();
        }
        assert_eq!(push_count.load(Ordering::SeqCst), 1);

        gate.notify_one();
        first_task.await.unwrap();

        tokio::time::timeout(Duration::from_secs(15), guard.coalescer.wait_settled())
            .await
            .expect("trailing push did not settle within 15s (30x window)");

        assert_eq!(
            push_count.load(Ordering::SeqCst),
            2,
            "expected gated burst of 10 fav.add calls to coalesce to exactly 2 pushes"
        );
        assert_eq!(load_favorites(&paths).unwrap().entries.len(), 10);
    }

    #[tokio::test]
    async fn existing_entry_with_other_os_path_is_listed_with_note_and_removable_by_id() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path().join("home"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();

        let now_str = format_timestamp(Timestamp::now().max(build_time_floor()));
        let mut unix_rec = sample_record("unix-entry", &now_str, "tower");
        unix_rec.path = "/srv/media/holiday.mp4".to_owned();
        let mut win_rec = sample_record("win-entry", &now_str, "tower");
        win_rec.path = r"C:\Users\me\Videos\holiday.mp4".to_owned();

        // 1. Inject BOTH `TargetOs::Unix` and `TargetOs::Windows` directly into
        //    `check_visibility_for_os` so this test exercises the exact Windows failure on every OS.
        let mut reg = Registry::new();
        register(&mut reg);
        let node = Node::new(paths.clone(), reg);
        let check_spec = legion_core::proto::ToolSpec {
            name: "fav.list".to_owned(),
            description: String::new(),
            effect: Effect::Read,
            input_schema: legion_core::input_schema::<Value>(),
        };
        let policy = legion_core::policy::Policy::default();
        let grant = policy.authorize("owner", &check_spec, &paths).unwrap();

        // On Windows, the seeded Unix `/srv/media/...` entry must STILL be visible with a note.
        let win_sees_unix =
            check_visibility_for_os(&paths, "tower", &grant, &unix_rec, TargetOs::Windows)
                .expect("Windows node must not hide existing Unix-path entry");
        assert!(win_sees_unix.local_checked.is_none());
        assert!(
            win_sees_unix
                .note
                .as_deref()
                .is_some_and(|n| n.contains("not valid")),
            "{win_sees_unix:?}"
        );
        // On Unix, the seeded Windows `C:\...` entry must STILL be visible with a note.
        let unix_sees_win =
            check_visibility_for_os(&paths, "tower", &grant, &win_rec, TargetOs::Unix)
                .expect("Unix node must not hide existing Windows-path entry");
        assert!(unix_sees_win.local_checked.is_none());
        assert!(
            unix_sees_win
                .note
                .as_deref()
                .is_some_and(|n| n.contains("not valid")),
            "{unix_sees_win:?}"
        );

        // 2. End-to-end: seed BOTH entries on disk and verify `fav.list` lists the other-OS entry
        //    with a note and `fav.remove` deletes it cleanly by id.
        let mut seed = FavoritesFile::default();
        seed.entries.insert("unix-entry".to_owned(), unix_rec);
        seed.entries.insert("win-entry".to_owned(), win_rec);
        std::fs::write(
            paths.config_file(FavoritesFile::FILE),
            seed.to_toml_string(),
        )
        .unwrap();

        let listed = node
            .call(Call::new(Door::Cli, "fav.list", json!({})))
            .await
            .unwrap();
        let entries = listed["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "{listed}");
        let other_id = if cfg!(windows) {
            "unix-entry"
        } else {
            "win-entry"
        };
        let other_view = entries.iter().find(|e| e["id"] == other_id).unwrap();
        assert!(
            other_view["note"]
                .as_str()
                .is_some_and(|n| n.contains("not valid")),
            "expected invalid-OS note on {other_id}: {other_view}"
        );

        let removed = node
            .call(Call::new(
                Door::Cli,
                "fav.remove",
                json!({ "id": other_id }),
            ))
            .await
            .unwrap();
        assert_eq!(removed["removed"], json!(true));
        let after = load_favorites(&paths).unwrap();
        assert!(!after.entries.contains_key(other_id));
        assert!(after.removed.contains_key(other_id));
    }

    #[test]
    fn equal_timestamp_removal_wins_regardless_of_actor_name() {
        let id = favorite_id("tower", "/srv/docs/spec.md");
        for (added_by, removed_on, add_ts, rem_ts) in [
            (
                "z_owner",
                "a_node",
                "2026-11-01T12:00:00.000Z",
                "2026-11-01T12:00:00.000Z",
            ),
            (
                "a_owner",
                "z_node",
                "2026-11-01T12:00:00.000Z",
                "2026-11-01T12:00:00.000Z",
            ),
            (
                "z_owner",
                "a_node",
                "2026-11-01T12:00:00.000Z",
                "2026-11-01T12:00:00Z",
            ),
        ] {
            let mut live = FavoritesFile::default();
            let mut rec = sample_record("spec", add_ts, "tower");
            rec.added_by = added_by.to_owned();
            live.entries.insert(id.clone(), rec);

            let mut rem = FavoritesFile::default();
            rem.removed.insert(
                id.clone(),
                FavoriteTombstone {
                    removed_at: rem_ts.to_owned(),
                    removed_on: removed_on.to_owned(),
                },
            );

            let ab = merge_favorites(&live, &rem);
            let ba = merge_favorites(&rem, &live);
            assert_eq!(ab, ba, "equal-timestamp merge must be commutative");
            assert!(
                !ab.entries.contains_key(&id) && ab.removed.contains_key(&id),
                "removal must beat live on equal timestamps even when added_by={added_by} > removed_on={removed_on}"
            );
        }
    }

    #[tokio::test]
    async fn three_offline_machines_starring_700_each_merge_cleanly_past_2000() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path().join("home"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();

        let ts = format_timestamp(Timestamp::now().max(build_time_floor()));
        let make_doc = |machine: &str| -> FavoritesFile {
            let mut f = FavoritesFile::default();
            for i in 0..700 {
                let path = format!("/srv/{machine}/item-{i:04}.txt");
                let id = favorite_id(machine, &path);
                let mut rec = sample_record(&id, &ts, machine);
                rec.machine = machine.to_owned();
                rec.path = path;
                f.entries.insert(id, rec);
            }
            f
        };
        let doc_a = make_doc("tower");
        let doc_b = make_doc("pi");
        let doc_c = make_doc("nas");

        // Apply all three merges cleanly on disk (2100 live entries total, > 1000 and > 2000).
        apply_favorites_merge_blocking(&paths, &doc_a, |_| Ok(())).unwrap();
        apply_favorites_merge_blocking(&paths, &doc_b, |_| Ok(())).unwrap();
        let outcome = apply_favorites_merge_blocking(&paths, &doc_c, |_| Ok(())).unwrap();
        assert_eq!(outcome.favorites.entries.len(), 2100);
        assert!(outcome.canonical_toml.len() <= MAX_FAVORITES_BYTES);

        let mut registry = Registry::new();
        register(&mut registry);
        let node = Node::new(paths.clone(), registry);

        // `fav.list` succeeds and returns all 2100 entries.
        let listed = node
            .call(Call::new(Door::Cli, "fav.list", json!({})))
            .await
            .unwrap();
        assert_eq!(listed["entries"].as_array().unwrap().len(), 2100);

        // `fav.add` enforces the local 1000 creation limit and reports the actual count (2100).
        let err = node
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "path": tmp.path().join("extra.txt").to_string_lossy() }),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Failed, "{err:?}");
        assert!(
            err.message.contains("2100") && err.message.contains("Remove some"),
            "expected count and removal guidance: {err:?}"
        );

        // `fav.remove` still works cleanly on the 2100-entry list.
        let first_id = listed["entries"][0]["id"].as_str().unwrap().to_owned();
        let removed = node
            .call(Call::new(
                Door::Cli,
                "fav.remove",
                json!({ "id": first_id }),
            ))
            .await
            .unwrap();
        assert_eq!(removed["removed"], json!(true));
        let after = node
            .call(Call::new(Door::Cli, "fav.list", json!({})))
            .await
            .unwrap();
        assert_eq!(after["entries"].as_array().unwrap().len(), 2099);
    }

    #[tokio::test]
    async fn crossing_4001_tombstones_and_overlimit_disk_file_never_wedge_favorites() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path().join("home"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();

        // 1. Seed 3999 recent tombstones on disk, then run 5 real `fav.add` + `fav.remove` pairs
        //    (crossing 4001+ tombstones). Every write must compact cleanly and never wedge.
        let now_str = format_timestamp(Timestamp::now().max(build_time_floor()));
        let mut seed = FavoritesFile::default();
        for i in 0..(MAX_RECEIVED_TOMBSTONES - 1) {
            seed.removed.insert(
                format!("old-tomb-{i:05}"),
                FavoriteTombstone {
                    removed_at: format!(
                        "2026-11-01T{:02}:{:02}:{:02}.000Z",
                        (i / 3600) % 24,
                        (i / 60) % 60,
                        i % 60
                    ),
                    removed_on: "tower".to_owned(),
                },
            );
        }
        std::fs::write(
            paths.config_file(FavoritesFile::FILE),
            seed.to_toml_string(),
        )
        .unwrap();

        let mut registry = Registry::new();
        register(&mut registry);
        let node = Node::new(paths.clone(), registry);

        for i in 0..5 {
            let p = tmp.path().join(format!("cycle-{i}.txt"));
            let added = node
                .call(Call::new(
                    Door::Cli,
                    "fav.add",
                    json!({ "path": p.to_string_lossy() }),
                ))
                .await
                .unwrap();
            let id = added["entry"]["id"].as_str().unwrap().to_owned();
            let removed = node
                .call(Call::new(Door::Cli, "fav.remove", json!({ "id": id })))
                .await
                .unwrap();
            assert_eq!(removed["removed"], json!(true));
            let listed = node
                .call(Call::new(Door::Cli, "fav.list", json!({})))
                .await
                .unwrap();
            assert!(listed["entries"].as_array().unwrap().is_empty());
        }
        let persisted = load_favorites(&paths).unwrap();
        assert!(
            persisted.removed.len() <= MAX_RECEIVED_TOMBSTONES,
            "persisted tombstones must stay capped: {}",
            persisted.removed.len()
        );

        // 2. Directly write a legacy/corrupted-by-older-version file with 4,500 tombstones on disk:
        //    lenient read in `fav.list` and subsequent `fav.add` must still succeed.
        let mut over = FavoritesFile::default();
        for i in 0..(MAX_RECEIVED_TOMBSTONES + 500) {
            over.removed.insert(
                format!("over-{i:05}"),
                FavoriteTombstone {
                    removed_at: now_str.clone(),
                    removed_on: "tower".to_owned(),
                },
            );
        }
        std::fs::write(
            paths.config_file(FavoritesFile::FILE),
            over.to_toml_string(),
        )
        .unwrap();

        let listed = node
            .call(Call::new(Door::Cli, "fav.list", json!({})))
            .await
            .unwrap();
        assert!(listed["entries"].as_array().unwrap().is_empty());
        let added = node
            .call(Call::new(
                Door::Cli,
                "fav.add",
                json!({ "path": tmp.path().join("recovered.txt").to_string_lossy() }),
            ))
            .await
            .unwrap();
        assert_eq!(added["existing"], json!(false));
        let final_doc = load_favorites(&paths).unwrap();
        assert_eq!(final_doc.entries.len(), 1);
        assert!(final_doc.removed.len() <= MAX_RECEIVED_TOMBSTONES);
    }

    #[tokio::test]
    async fn byte_cap_overflow_during_merge_drops_oldest_deterministically_and_fav_list_reports_it()
    {
        // Build two valid `< 4 MiB` documents whose union exceeds `MAX_FAVORITES_BYTES` (4 MiB).
        let long_label = "x".repeat(MAX_LABEL_CHARS);
        let seg = "segment/".repeat(260);
        let mut doc_a = FavoritesFile::default();
        let mut doc_b = FavoritesFile::default();
        for i in 0..1_000 {
            let ts_a = format!(
                "2026-11-01T{:02}:{:02}:{:02}.000Z",
                i / 3600,
                (i / 60) % 60,
                i % 60
            );
            let path_a = format!("/srv/a/item-{i:04}/{seg}");
            let id_a = favorite_id("tower", &path_a);
            let mut rec_a = sample_record(&id_a, &ts_a, "tower");
            rec_a.path = path_a;
            rec_a.label = Some(long_label.clone());
            doc_a.entries.insert(id_a, rec_a);

            let j = i + 1_000;
            let ts_b = format!(
                "2026-11-02T{:02}:{:02}:{:02}.000Z",
                j / 3600,
                (j / 60) % 60,
                j % 60
            );
            let path_b = format!("/srv/b/item-{i:04}/{seg}");
            let id_b = favorite_id("pi", &path_b);
            let mut rec_b = sample_record(&id_b, &ts_b, "pi");
            rec_b.machine = "pi".to_owned();
            rec_b.path = path_b;
            rec_b.label = Some(long_label.clone());
            doc_b.entries.insert(id_b, rec_b);
        }
        assert!(doc_a.to_toml_string().len() <= MAX_FAVORITES_BYTES);
        assert!(doc_b.to_toml_string().len() <= MAX_FAVORITES_BYTES);
        let raw_union = merge_favorites(&doc_a, &doc_b);
        assert!(raw_union.to_toml_string().len() > MAX_FAVORITES_BYTES);

        // Merging in either order produces the EXACT same compacted document <= MAX_FAVORITES_BYTES,
        // dropping oldest-added entries (from `doc_a`) and keeping all newer entries (`doc_b`).
        let tmp1 = tempfile::tempdir().unwrap();
        let paths1 = Paths::under(tmp1.path().join("home"));
        std::fs::create_dir_all(paths1.config_dir()).unwrap();
        std::fs::write(paths1.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        apply_favorites_merge_blocking(&paths1, &doc_a, |_| Ok(())).unwrap();
        let out1 = apply_favorites_merge_blocking(&paths1, &doc_b, |_| Ok(())).unwrap();

        let tmp2 = tempfile::tempdir().unwrap();
        let paths2 = Paths::under(tmp2.path().join("home"));
        std::fs::create_dir_all(paths2.config_dir()).unwrap();
        std::fs::write(paths2.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        apply_favorites_merge_blocking(&paths2, &doc_b, |_| Ok(())).unwrap();
        let out2 = apply_favorites_merge_blocking(&paths2, &doc_a, |_| Ok(())).unwrap();

        assert_eq!(
            out1.canonical_toml, out2.canonical_toml,
            "byte-cap truncation must be deterministic regardless of merge order"
        );
        assert!(out1.canonical_toml.len() <= MAX_FAVORITES_BYTES);
        assert!(out1.favorites.entries.len() < 2000);
        // Every newer entry from `doc_b` survived; the very oldest entry from `doc_a` was dropped.
        for id in doc_b.entries.keys() {
            assert!(
                out1.favorites.entries.contains_key(id),
                "newer entry {id} must survive byte-cap compaction"
            );
        }
        // No more were dropped than had to be: the newest of them does not fit any more.
        let mut one_more = out1.favorites.clone();
        let (id, rec) = doc_a
            .entries
            .iter()
            .filter(|(id, _)| !one_more.entries.contains_key(*id))
            .max_by_key(|(_, rec)| rec.added_at.clone())
            .unwrap();
        one_more.entries.insert(id.clone(), rec.clone());
        assert!(one_more.to_toml_string().len() > MAX_FAVORITES_BYTES);
        let oldest_a = favorite_id("tower", &format!("/srv/a/item-0000/{seg}"));
        assert!(
            !out1.favorites.entries.contains_key(&oldest_a),
            "oldest-added entry should be dropped first"
        );

        // `fav.list` tells the user that oldest-added entries were dropped for size.
        let mut registry = Registry::new();
        register(&mut registry);
        let node = Node::new(paths1.clone(), registry);
        let listed = node
            .call(Call::new(Door::Cli, "fav.list", json!({})))
            .await
            .unwrap();
        assert_eq!(listed["truncated_by_size"], json!(true), "{listed}");
        assert!(
            listed["notice"]
                .as_str()
                .is_some_and(|n| n.contains("4 MiB") && n.contains("dropped")),
            "expected truncation notice in fav.list: {listed}"
        );
    }

    #[tokio::test]
    async fn property_hammer_add_set_remove_merge_at_limits_never_wedges_fav_list() {
        let _skip = legion_core::config::testing::skip_disk_flushes();
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path().join("home"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();

        // Seed right at the local live limit (998 entries) and right at the tombstone cap (3998).
        let now_str = format_timestamp(Timestamp::now().max(build_time_floor()));
        let mut seed = FavoritesFile::default();
        for i in 0..998 {
            let p = format!("/srv/seed/f-{i:04}.txt");
            let id = favorite_id("tower", &p);
            let mut rec = sample_record(&id, &now_str, "tower");
            rec.path = p;
            seed.entries.insert(id, rec);
        }
        for i in 0..3998 {
            seed.removed.insert(
                format!("seed-tomb-{i:04}"),
                FavoriteTombstone {
                    removed_at: now_str.clone(),
                    removed_on: "tower".to_owned(),
                },
            );
        }
        std::fs::write(
            paths.config_file(FavoritesFile::FILE),
            seed.to_toml_string(),
        )
        .unwrap();

        let mut registry = Registry::new();
        register(&mut registry);
        let node = Node::new(paths.clone(), registry);

        let mut rng: u64 = 0x5eed_cafe_1234_5678;
        let mut next_u64 = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let mut known_ids: Vec<String> = seed.entries.keys().cloned().collect();
        const STEPS: usize = 32;
        for step in 0..STEPS {
            let op = next_u64() % 4;
            match op {
                0 => {
                    // fav.add (may hit 1000 local cap or succeed).
                    let p = format!("/srv/hammer/item-{step:04}.txt");
                    let res = node
                        .call(Call::new(
                            Door::Cli,
                            "fav.add",
                            json!({ "machine": "pi", "path": p, "pinned": step % 3 == 0 }),
                        ))
                        .await;
                    if let Ok(val) = res {
                        let id = val["entry"]["id"].as_str().unwrap().to_owned();
                        if !known_ids.contains(&id) {
                            known_ids.push(id);
                        }
                    }
                }
                1 => {
                    // fav.set on a known id (may be NotFound if already removed).
                    if !known_ids.is_empty() {
                        let idx = (next_u64() as usize) % known_ids.len();
                        let id = known_ids[idx].clone();
                        let _ = node
                            .call(Call::new(
                                Door::Cli,
                                "fav.set",
                                json!({ "id": id, "label": format!("L-{step}"), "pinned": step % 2 == 0 }),
                            ))
                            .await;
                    }
                }
                2 => {
                    // fav.remove (pushes tombstones past 4000 repeatedly).
                    if !known_ids.is_empty() {
                        let idx = (next_u64() as usize) % known_ids.len();
                        let id = known_ids[idx].clone();
                        let _ = node
                            .call(Call::new(Door::Cli, "fav.remove", json!({ "id": id })))
                            .await;
                    }
                }
                _ => {
                    // Merge a burst of peer additions + tombstones.
                    let mut peer = FavoritesFile::default();
                    for k in 0..8 {
                        let p = format!("/srv/peer/step-{step}-{k}.txt");
                        let id = favorite_id("nas", &p);
                        let mut rec = sample_record(&id, &now_str, "nas");
                        rec.machine = "nas".to_owned();
                        rec.path = p;
                        peer.entries.insert(id.clone(), rec);
                        if !known_ids.contains(&id) {
                            known_ids.push(id);
                        }
                        peer.removed.insert(
                            format!("peer-tomb-{step}-{k}"),
                            FavoriteTombstone {
                                removed_at: now_str.clone(),
                                removed_on: "nas".to_owned(),
                            },
                        );
                    }
                    apply_favorites_merge_blocking(&paths, &peer, |_| Ok(())).unwrap();
                }
            }
            // Invariant: EVERY subsequent `fav.list` succeeds and disk file stays valid & bounded.
            let listed = node
                .call(Call::new(Door::Cli, "fav.list", json!({})))
                .await
                .expect("fav.list must never wedge after any sequence of tool calls");
            assert!(listed["entries"].is_array());
            let disk_bytes = std::fs::read(paths.config_file(FavoritesFile::FILE)).unwrap();
            assert!(disk_bytes.len() <= MAX_FAVORITES_BYTES);
            if step % 4 == 3 || step + 1 == STEPS {
                let parsed =
                    parse_favorites_bytes(Path::new("favorites.toml"), &disk_bytes).unwrap();
                assert!(parsed.removed.len() <= MAX_RECEIVED_TOMBSTONES);
            }
        }
    }

    #[test]
    fn apply_path_change_file_folder_boundary_windows_case_collision_and_merge() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);
        let target = paths.config_file(FavoritesFile::FILE);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();

        let t1 = "2026-01-10T10:00:00.000Z";
        let t2 = "2026-01-10T11:00:00.000Z";
        let mut initial = FavoritesFile::default();
        let mut add_entry =
            |machine: &str, path: &str, kind: FavoriteKind, label: Option<&str>, pinned: bool| {
                let id = favorite_id(machine, path);
                let mut rec = sample_record(path, t1, machine);
                rec.machine = machine.to_owned();
                rec.path = path.to_owned();
                rec.kind = kind;
                rec.label = label.map(str::to_owned);
                rec.pinned = pinned;
                rec.added_by = "owner".to_owned();
                initial.entries.insert(id.clone(), rec);
                id
            };

        // Entries on `tower`:
        let id_dir = add_entry(
            "tower",
            "/home/me/a",
            FavoriteKind::Dir,
            Some("Folder A"),
            false,
        );
        let id_child = add_entry(
            "tower",
            "/home/me/a/plan.md",
            FavoriteKind::File,
            Some("Plan"),
            true,
        );
        let id_boundary = add_entry(
            "tower",
            "/home/me/ab/other.md",
            FavoriteKind::File,
            None,
            false,
        );
        let id_peer = add_entry(
            "pi",
            "/home/me/a/plan.md",
            FavoriteKind::File,
            Some("Pi Copy"),
            true,
        );
        let id_win_nested = add_entry(
            "tower",
            "c:/users/me/NOTES/Sub/Plan.md",
            FavoriteKind::File,
            Some("Win"),
            true,
        );
        let id_win_case = add_entry(
            "tower",
            r"C:\Users\me\Case.md",
            FavoriteKind::File,
            Some("CaseLabel"),
            false,
        );
        let id_src_overwrite = add_entry(
            "tower",
            "/home/me/src.md",
            FavoriteKind::File,
            Some("From Src"),
            true,
        );
        let id_dst_overwrite = add_entry(
            "tower",
            "/home/me/dst.md",
            FavoriteKind::File,
            Some("Keep Dst"),
            false,
        );
        let id_src_overwrite2 = add_entry(
            "tower",
            "/home/me/src2.md",
            FavoriteKind::File,
            Some("Carry Label"),
            false,
        );
        let id_dst_overwrite2 =
            add_entry("tower", "/home/me/dst2.md", FavoriteKind::File, None, false);
        // Prior tombstone at a destination id must be superseded cleanly.
        let new_child_id = favorite_id("tower", "/home/me/b/plan.md");
        initial.removed.insert(
            new_child_id.clone(),
            FavoriteTombstone {
                removed_at: t2.to_owned(),
                removed_on: "pi".to_owned(),
            },
        );
        // Tilde entry matching home-expanded move.
        let id_tilde = add_entry(
            "tower",
            "~/docs/guide.md",
            FavoriteKind::File,
            Some("Guide"),
            false,
        );

        let peer_snapshot = initial.clone();
        write_favorites_atomically(&target, &initial.to_toml_string()).unwrap();

        // 1. Folder rename `/home/me/a` -> `/home/me/b` moves folder + child, ignores `/home/me/ab` and `pi`.
        let r1 = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: "/home/me/a".to_owned(),
                to: "/home/me/b".to_owned(),
                is_dir: true,
            },
        )
        .unwrap();
        assert_eq!(r1.moved, 2);
        let after1 = load_favorites(&paths).unwrap();
        assert!(!after1.entries.contains_key(&id_dir));
        assert!(!after1.entries.contains_key(&id_child));
        assert!(after1.removed.contains_key(&id_dir));
        assert!(after1.removed.contains_key(&id_child));
        assert!(after1.entries.contains_key(&id_boundary));
        assert!(after1.entries.contains_key(&id_peer));
        let moved_child = after1.entries.get(&new_child_id).unwrap();
        assert_eq!(moved_child.path, "/home/me/b/plan.md");
        assert_eq!(moved_child.label.as_deref(), Some("Plan"));
        assert!(moved_child.pinned);
        assert!(moved_child.added_at.as_str() > t2);

        // Merge with a peer that still had the old snapshot converges to the moved entries.
        let merged = merge_favorites(&peer_snapshot, &after1);
        assert!(!merged.entries.contains_key(&id_child));
        assert!(merged.entries.contains_key(&new_child_id));
        assert_eq!(merged.entries[&new_child_id].path, "/home/me/b/plan.md");
        assert_eq!(merged.entries[&id_peer].path, "/home/me/a/plan.md");

        // 2. Windows-style case- and separator-insensitive folder rename preserves descendant case.
        let r_win = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: r"C:\Users\me\Notes".to_owned(),
                to: r"C:\Users\me\Writing".to_owned(),
                is_dir: true,
            },
        )
        .unwrap();
        assert_eq!(r_win.moved, 1);
        let after_win = load_favorites(&paths).unwrap();
        assert!(!after_win.entries.contains_key(&id_win_nested));
        let new_win_id = favorite_id("tower", r"C:\Users\me\Writing\Sub\Plan.md");
        assert_eq!(
            after_win.entries[&new_win_id].path,
            r"C:\Users\me\Writing\Sub\Plan.md"
        );

        // 3. Windows case-only rename updates in place without creating a tombstone.
        let r_case = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: r"C:\Users\me\Case.md".to_owned(),
                to: r"C:\Users\me\case.md".to_owned(),
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(r_case.moved, 1);
        let after_case = load_favorites(&paths).unwrap();
        assert!(after_case.entries.contains_key(&id_win_case));
        assert!(!after_case.removed.contains_key(&id_win_case));
        assert_eq!(
            after_case.entries[&id_win_case].path,
            r"C:\Users\me\case.md"
        );
        assert_eq!(
            after_case.entries[&id_win_case].label.as_deref(),
            Some("CaseLabel")
        );
        // Merge with old snapshot keeps the new case.
        let merged_case = merge_favorites(&peer_snapshot, &after_case);
        assert_eq!(
            merged_case.entries[&id_win_case].path,
            r"C:\Users\me\case.md"
        );

        // 4. Collision merge: pinned is OR'd, existing non-empty label kept, empty label adopts source's.
        let r_col1 = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: "/home/me/src.md".to_owned(),
                to: "/home/me/dst.md".to_owned(),
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(r_col1.moved, 1);
        let r_col2 = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: "/home/me/src2.md".to_owned(),
                to: "/home/me/dst2.md".to_owned(),
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(r_col2.moved, 1);
        let after_col = load_favorites(&paths).unwrap();
        assert!(!after_col.entries.contains_key(&id_src_overwrite));
        assert!(after_col.removed.contains_key(&id_src_overwrite));
        assert!(after_col.entries[&id_dst_overwrite].pinned);
        assert_eq!(
            after_col.entries[&id_dst_overwrite].label.as_deref(),
            Some("Keep Dst")
        );
        assert!(!after_col.entries.contains_key(&id_src_overwrite2));
        assert_eq!(
            after_col.entries[&id_dst_overwrite2].label.as_deref(),
            Some("Carry Label")
        );

        // 5. Tilde-stored favourite rewritten when home-expanded path moves.
        let from_abs = home.join("docs/guide.md").to_string_lossy().into_owned();
        let to_abs = home.join("docs/handbook.md").to_string_lossy().into_owned();
        let r_tilde = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: from_abs,
                to: to_abs,
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(r_tilde.moved, 1);
        let after_tilde = load_favorites(&paths).unwrap();
        assert!(!after_tilde.entries.contains_key(&id_tilde));
        let new_tilde_id = favorite_id("tower", "~/docs/handbook.md");
        assert_eq!(
            after_tilde.entries[&new_tilde_id].path,
            "~/docs/handbook.md"
        );

        // 6. Removed drops exact and nested favourites, leaves boundary and other machines untouched.
        let r_rm = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Removed {
                path: "/home/me/b".to_owned(),
                is_dir: true,
            },
        )
        .unwrap();
        assert_eq!(r_rm.removed, 2);
        let after_rm = load_favorites(&paths).unwrap();
        assert!(!after_rm.entries.contains_key(&new_child_id));
        assert!(after_rm.removed.contains_key(&new_child_id));
        assert!(after_rm.entries.contains_key(&id_boundary));
        assert!(after_rm.entries.contains_key(&id_peer));
    }

    #[test]
    fn apply_path_change_500_entry_folder_rename_and_lock_busy() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let target = paths.config_file(FavoritesFile::FILE);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();

        let t1 = "2026-01-10T10:00:00.000Z";
        let mut initial = FavoritesFile::default();
        for i in 0..500 {
            let p = format!("/home/me/bulk/item-{i:03}.txt");
            let id = favorite_id("tower", &p);
            let mut rec = sample_record(&p, t1, "tower");
            rec.machine = "tower".to_owned();
            rec.path = p;
            initial.entries.insert(id, rec);
        }
        write_favorites_atomically(&target, &initial.to_toml_string()).unwrap();

        let report = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: "/home/me/bulk".to_owned(),
                to: "/home/me/bulk-moved".to_owned(),
                is_dir: true,
            },
        )
        .unwrap();
        assert_eq!(report.moved, 500);
        let after = load_favorites(&paths).unwrap();
        assert_eq!(after.entries.len(), 500);
        assert_eq!(after.removed.len(), 500);
        assert!(
            after
                .entries
                .values()
                .all(|rec| rec.path.starts_with("/home/me/bulk-moved/"))
        );

        // Busy lock times out cleanly with ErrorCode::Busy.
        let lock_path = favorites_lock_path(&paths);
        let _held =
            FileLock::acquire_timeout(&lock_path, LockMode::Exclusive, Duration::from_secs(2))
                .unwrap();
        let err = apply_path_change_blocking_with_timeout(
            &paths,
            "tower",
            PathChange::Moved {
                from: "/home/me/bulk-moved".to_owned(),
                to: "/home/me/bulk-2".to_owned(),
                is_dir: true,
            },
            None,
            Duration::from_millis(25),
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
    }

    #[test]
    fn apply_path_change_handles_windows_verbatim_and_short_aliases_and_preserves_added_at() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);
        let target = paths.config_file(FavoritesFile::FILE);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();

        let t1 = "2026-01-10T10:00:00.000Z";
        let mut initial = FavoritesFile::default();

        // 1. Stored without \\?\ prefix; moved with \\?\ verbatim prefix (as Windows canonicalize returns).
        let stored_win = r"C:\Users\me\notes\plan.md";
        let id_win = favorite_id("tower", stored_win);
        let mut rec_win = sample_record("win", t1, "tower");
        rec_win.machine = "tower".to_owned();
        rec_win.path = stored_win.to_owned();
        rec_win.label = Some("plan.md".to_owned());
        rec_win.pinned = true;
        initial.entries.insert(id_win.clone(), rec_win);

        // 2. Stored with Windows 8.3 short path; case-only rename passes both canonical and raw.
        let stored_short = r"C:\Users\me\AppData\Local\LONGFO~1\Plan.md";
        let id_short = favorite_id("tower", stored_short);
        let mut rec_short = sample_record("short", t1, "tower");
        rec_short.machine = "tower".to_owned();
        rec_short.path = stored_short.to_owned();
        rec_short.label = Some("Custom Plan".to_owned());
        rec_short.pinned = true;
        initial.entries.insert(id_short.clone(), rec_short);

        // 3. Folder with auto-label matching folder name -> dropped on rename; nested file keeps its label.
        let folder_path = "/home/me/notes";
        let id_folder = favorite_id("tower", folder_path);
        let mut rec_folder = sample_record("folder", t1, "tower");
        rec_folder.machine = "tower".to_owned();
        rec_folder.path = folder_path.to_owned();
        rec_folder.kind = FavoriteKind::Dir;
        rec_folder.label = Some("notes".to_owned());
        rec_folder.pinned = true;
        initial.entries.insert(id_folder.clone(), rec_folder);

        let nested_path = "/home/me/notes/alpha.md";
        let id_nested = favorite_id("tower", nested_path);
        let mut rec_nested = sample_record("nested", t1, "tower");
        rec_nested.machine = "tower".to_owned();
        rec_nested.path = nested_path.to_owned();
        rec_nested.label = Some("alpha.md".to_owned());
        initial.entries.insert(id_nested.clone(), rec_nested);

        write_favorites_atomically(&target, &initial.to_toml_string()).unwrap();

        // Move with \\?\ verbatim paths: matches stored path, strips \\?\, drops stale "plan.md" label,
        // and preserves original `added_at` because no tombstone sits at the destination.
        let r_verb = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: r"\\?\C:\Users\me\notes\plan.md".to_owned(),
                to: r"\\?\C:\Users\me\notes\roadmap.md".to_owned(),
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(r_verb.moved, 1);
        let after_verb = load_favorites(&paths).unwrap();
        let new_win_id = favorite_id("tower", r"C:\Users\me\notes\roadmap.md");
        let moved_win = after_verb.entries.get(&new_win_id).unwrap();
        assert_eq!(moved_win.path, r"C:\Users\me\notes\roadmap.md");
        assert_eq!(moved_win.label, None);
        assert_eq!(moved_win.added_at, t1);

        // Case-only rename with 8.3 raw alias and canonical long-name primary: updates spelling in place.
        let r_short = apply_path_change_with_aliases_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: r"\\?\C:\Users\me\AppData\Local\LongFolderName\Plan.md".to_owned(),
                to: r"\\?\C:\Users\me\AppData\Local\LongFolderName\plan.md".to_owned(),
                is_dir: false,
            },
            Some(PathChange::Moved {
                from: r"C:\Users\me\AppData\Local\LONGFO~1\Plan.md".to_owned(),
                to: r"C:\Users\me\AppData\Local\LONGFO~1\plan.md".to_owned(),
                is_dir: false,
            }),
        )
        .unwrap();
        assert_eq!(r_short.moved, 1);
        let after_short = load_favorites(&paths).unwrap();
        let moved_short = after_short.entries.get(&id_short).unwrap();
        assert_eq!(
            moved_short.path,
            r"C:\Users\me\AppData\Local\LONGFO~1\plan.md"
        );
        assert_eq!(moved_short.label.as_deref(), Some("Custom Plan"));
        assert!(moved_short.added_at.as_str() > t1);

        // Folder rename drops stale folder-name label on the folder itself, keeps descendant label,
        // and preserves original `added_at` for both.
        let r_dir = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: "/home/me/notes".to_owned(),
                to: "/home/me/writing".to_owned(),
                is_dir: true,
            },
        )
        .unwrap();
        assert_eq!(r_dir.moved, 2);
        let after_dir = load_favorites(&paths).unwrap();
        let new_folder_id = favorite_id("tower", "/home/me/writing");
        let new_nested_id = favorite_id("tower", "/home/me/writing/alpha.md");
        assert_eq!(after_dir.entries[&new_folder_id].label, None);
        assert_eq!(after_dir.entries[&new_folder_id].added_at, t1);
        assert_eq!(
            after_dir.entries[&new_nested_id].label.as_deref(),
            Some("alpha.md")
        );
        assert_eq!(after_dir.entries[&new_nested_id].added_at, t1);
    }

    #[test]
    fn apply_path_change_keeps_favorites_lock_held_across_write() {
        // Verifies the exclusive lock is STILL held at the moment favorites.toml is written
        // (kills M4b: releasing the lock before the write).
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let target = paths.config_file(FavoritesFile::FILE);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();

        let t1 = "2026-01-10T10:00:00.000Z";
        let mut initial = FavoritesFile::default();
        let old_p = "/home/me/lock-check.md";
        let id = favorite_id("tower", old_p);
        let mut rec = sample_record("lock", t1, "tower");
        rec.machine = "tower".to_owned();
        rec.path = old_p.to_owned();
        initial.entries.insert(id, rec);
        write_favorites_atomically(&target, &initial.to_toml_string()).unwrap();

        let saw_lock_still_held = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&saw_lock_still_held);
        PATH_CHANGE_BEFORE_WRITE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |lock_path: &Path| {
                let contender = FileLock::acquire_timeout(
                    lock_path,
                    LockMode::Exclusive,
                    Duration::from_millis(15),
                );
                flag.store(contender.is_err(), std::sync::atomic::Ordering::SeqCst);
            }));
        });
        struct ClearHook;
        impl Drop for ClearHook {
            fn drop(&mut self) {
                PATH_CHANGE_BEFORE_WRITE_HOOK.with(|slot| {
                    *slot.borrow_mut() = None;
                });
            }
        }
        let _clear = ClearHook;

        let report = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: old_p.to_owned(),
                to: "/home/me/lock-check-renamed.md".to_owned(),
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(report.moved, 1);
        assert!(
            saw_lock_still_held.load(std::sync::atomic::Ordering::SeqCst),
            "favorites.lock must stay held across the atomic write"
        );
    }

    #[test]
    fn canonical_and_case_folding_matching_handles_symlinked_roots_and_case_only_renames() {
        // Case-insensitive Unix volume (such as default macOS APFS): case-folded comparison matches
        // differing case and rewrites case-only renames cleanly.
        assert_eq!(
            rewrite_path_for_move_with_case(
                "/var/folders/tmp/PLAN.MD",
                "/var/folders/tmp/plan.md",
                "/var/folders/tmp/roadmap.md",
                false,
                None,
                true,
            ),
            Some(("/var/folders/tmp/roadmap.md".to_owned(), true))
        );
        assert_eq!(
            rewrite_path_for_move_with_case(
                "/var/folders/tmp/Plan.md",
                "/var/folders/tmp/Plan.md",
                "/var/folders/tmp/plan.md",
                false,
                None,
                true,
            ),
            Some(("/var/folders/tmp/plan.md".to_owned(), true))
        );
        // Case-sensitive Unix volume (Linux ext4): differing case must NOT match.
        assert_eq!(
            rewrite_path_for_move_with_case(
                "/home/me/PLAN.MD",
                "/home/me/plan.md",
                "/home/me/roadmap.md",
                false,
                None,
                false,
            ),
            None
        );

        // Cross-form canonical match (simulating macOS `/var` -> `/private/var` symlink):
        // favourite stored via symlinked root, move reported via canonical target (and vice versa).
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let real_root = dir.path().join("private_var");
            let notes = real_root.join("notes");
            std::fs::create_dir_all(&notes).unwrap();
            let link_root = dir.path().join("var_link");
            std::os::unix::fs::symlink(&real_root, &link_root).unwrap();

            let paths = Paths::under(dir.path().join("legion"));
            let target = paths.config_file(FavoritesFile::FILE);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();

            let stored_via_link = link_root.join("notes").join("plan.md");
            let canon_from = real_root.join("notes").join("plan.md");
            let canon_to = real_root.join("notes").join("roadmap.md");
            std::fs::write(&canon_to, b"moved").unwrap();

            let t1 = "2026-01-10T10:00:00.000Z";
            let mut initial = FavoritesFile::default();
            let stored_str = stored_via_link.to_string_lossy().into_owned();
            let id = favorite_id("tower", &stored_str);
            let mut rec = sample_record("mac", t1, "tower");
            rec.machine = "tower".to_owned();
            rec.path = stored_str;
            initial.entries.insert(id, rec);
            write_favorites_atomically(&target, &initial.to_toml_string()).unwrap();

            // Move given only with canonical paths (no raw alias) still matches symlink-stored fav!
            let r = apply_path_change_blocking(
                &paths,
                "tower",
                PathChange::Moved {
                    from: canon_from.to_string_lossy().into_owned(),
                    to: canon_to.to_string_lossy().into_owned(),
                    is_dir: false,
                },
            )
            .unwrap();
            assert_eq!(r.moved, 1);
            let after = load_favorites(&paths).unwrap();
            let canon_to_resolved = std::fs::canonicalize(&canon_to).unwrap();
            let expected_id = favorite_id("tower", &canon_to_resolved.to_string_lossy());
            assert!(after.entries.contains_key(&expected_id));
        }
    }

    /// A command that ends between the two writes must not leave a favourite without an identity.
    #[test]
    fn a_moved_favourite_has_its_identity_before_its_new_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        let (old, new) = (home.join("plan.md"), home.join("roadmap.md"));
        std::fs::write(&old, "# Plan").unwrap();
        let id_of = |path: &Path| favorite_id("tower", &path.to_string_lossy());
        let mut record = sample_record("plan", "2026-01-10T10:00:00.000Z", "tower");
        record.machine = "tower".to_owned();
        record.path = old.to_string_lossy().into_owned();
        let mut favorites = FavoritesFile::default();
        favorites.entries.insert(id_of(&old), record.clone());
        write_favorites_for_test(&paths, &favorites);
        crate::fav_identity::record_entry_blocking(&paths, &id_of(&old), &record, &old);
        std::fs::rename(&old, &new).unwrap();

        let identities = {
            let paths = paths.clone();
            move || crate::fav_identity::load_sidecar(&paths).entries
        };
        let index = identities()[&id_of(&old)].index;
        let ids = [id_of(&old), id_of(&new)];
        let seen = std::rc::Rc::new(std::cell::Cell::new(false));
        PATH_CHANGE_BEFORE_WRITE_HOOK.with(|slot| {
            let (seen, identities, ids) = (seen.clone(), identities.clone(), ids.clone());
            *slot.borrow_mut() = Some(Box::new(move |_| {
                let now = identities();
                assert_eq!(ids.each_ref().map(|id| now[id].index), [index, index]);
                seen.set(true);
            }));
        });
        let report = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: old.to_string_lossy().into_owned(),
                to: new.to_string_lossy().into_owned(),
                is_dir: false,
            },
        )
        .unwrap();
        PATH_CHANGE_BEFORE_WRITE_HOOK.with(|slot| slot.borrow_mut().take());
        assert!(seen.get());
        assert_eq!(report.moved, 1);
        let after = identities();
        assert_eq!(after.keys().collect::<Vec<_>>(), [&ids[1]]);
        assert_eq!(after[&ids[1]].index, index);
    }

    #[test]
    fn apply_path_change_rejects_unclean_raw_alias_and_uses_sidecar_canonical_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let notes = home.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        let target = paths.config_file(FavoritesFile::FILE);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();

        let t1 = "2026-01-10T10:00:00.000Z";
        let mut initial = FavoritesFile::default();

        // N2: Stored `~/notes/a.md`, raw `to` contains `..` (`~/notes/../notes/b.md`), plus
        // `~/notes/c.md` moved with raw `to` containing `.//` (`~/notes/.//d.md`). Both must fall
        // back to the clean canonical spelling instead of failing `favorites.toml` validation.
        let id_a = favorite_id("tower", "~/notes/a.md");
        let mut rec_a = sample_record("a", t1, "tower");
        rec_a.machine = "tower".to_owned();
        rec_a.path = "~/notes/a.md".to_owned();
        initial.entries.insert(id_a, rec_a);

        let id_c = favorite_id("tower", "~/notes/c.md");
        let mut rec_c = sample_record("c", t1, "tower");
        rec_c.machine = "tower".to_owned();
        rec_c.path = "~/notes/c.md".to_owned();
        initial.entries.insert(id_c, rec_c);

        // N3: Capture records a real `canonical_path` (verbatim prefix stripped on Windows) and
        // matches moves using the normalized canonical path.
        let canon_src = notes.join("real-plan.md");
        let canon_dst = notes.join("real-roadmap.md");
        std::fs::write(&canon_src, b"plan").unwrap();
        let stored_real = "~/notes/real-plan.md";
        let id_real = favorite_id("tower", stored_real);
        let mut rec_real = sample_record("real", t1, "tower");
        rec_real.machine = "tower".to_owned();
        rec_real.path = stored_real.to_owned();
        initial.entries.insert(id_real.clone(), rec_real.clone());

        write_favorites_atomically(&target, &initial.to_toml_string()).unwrap();

        // Verify capture itself populates `canonical_path` (kills N3b-no-capture-canonical).
        crate::fav_identity::record_entry_blocking(&paths, &id_real, &rec_real, &canon_src);
        let captured_canon = crate::fav_identity::load_sidecar(&paths)
            .entries
            .get(&id_real)
            .and_then(|e| e.canonical_path.clone())
            .expect("record_entry_blocking must store canonical_path in sidecar");
        let expected_src_canon = strip_windows_verbatim_prefix_str(
            &std::fs::canonicalize(&canon_src).unwrap().to_string_lossy(),
        )
        .into_owned();
        assert_eq!(captured_canon, expected_src_canon);

        // N2 case 1: raw `to` has `..`.
        let r_dotdot = apply_path_change_with_aliases_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: notes.join("a.md").to_string_lossy().into_owned(),
                to: notes.join("b.md").to_string_lossy().into_owned(),
                is_dir: false,
            },
            Some(PathChange::Moved {
                from: "~/notes/a.md".to_owned(),
                to: "~/notes/../notes/b.md".to_owned(),
                is_dir: false,
            }),
        )
        .unwrap();
        assert_eq!(r_dotdot.moved, 1);
        let after1 = load_favorites(&paths).unwrap();
        assert!(
            after1
                .entries
                .contains_key(&favorite_id("tower", "~/notes/b.md"))
        );

        // N2 case 2: raw `to` has `.//`.
        let r_slash = apply_path_change_with_aliases_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: notes.join("c.md").to_string_lossy().into_owned(),
                to: notes.join("d.md").to_string_lossy().into_owned(),
                is_dir: false,
            },
            Some(PathChange::Moved {
                from: "~/notes/c.md".to_owned(),
                to: "~/notes/.//d.md".to_owned(),
                is_dir: false,
            }),
        )
        .unwrap();
        assert_eq!(r_slash.moved, 1);
        let after2 = load_favorites(&paths).unwrap();
        assert!(
            after2
                .entries
                .contains_key(&favorite_id("tower", "~/notes/d.md"))
        );

        // N3: On Windows, even if the cached `canonical_path` carries a `\\?\` verbatim prefix,
        // the matcher normalizes it the same way as `from` and matches the move cleanly.
        #[cfg(windows)]
        {
            let mut sc_verb = crate::fav_identity::load_sidecar(&paths);
            if let Some(entry) = sc_verb.entries.get_mut(&id_real) {
                entry.canonical_path = Some(format!(r"\\?\{expected_src_canon}"));
            }
            crate::fav_identity::save_sidecar(&paths, &sc_verb).unwrap();
        }

        std::fs::rename(&canon_src, &canon_dst).unwrap();
        let r_sidecar = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: expected_src_canon,
                to: strip_windows_verbatim_prefix_str(
                    &std::fs::canonicalize(&canon_dst).unwrap().to_string_lossy(),
                )
                .into_owned(),
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(r_sidecar.moved, 1);
        assert_eq!(r_sidecar.rewritten_ids.len(), 1);
        let (old_id, new_id) = &r_sidecar.rewritten_ids[0];
        assert_eq!(old_id, &id_real);
        let after3 = load_favorites(&paths).unwrap();
        assert!(
            !after3.entries.contains_key(&id_real),
            "old favourite id must be rewritten: {:?}",
            after3.entries
        );
        let rewritten = after3
            .entries
            .get(new_id)
            .expect("sidecar canonical_path must write new favourite entry");
        let home_str = paths.home().map(|p| p.to_string_lossy().into_owned());
        let fold_case = cfg!(windows)
            || volume_case_insensitive(&canon_dst.to_string_lossy(), home_str.as_deref());
        let actual_expanded = expand_tilde_with_home(&rewritten.path, home_str.as_deref());
        let actual_canon =
            canonicalize_existing_ancestor(&actual_expanded).unwrap_or(actual_expanded);
        let expected_dst_canon = canonicalize_existing_ancestor(&canon_dst.to_string_lossy())
            .unwrap_or_else(|| canon_dst.to_string_lossy().into_owned());
        assert_eq!(
            normalize_path_for_match(
                strip_windows_verbatim_prefix_str(&actual_canon).as_ref(),
                fold_case,
            ),
            normalize_path_for_match(
                strip_windows_verbatim_prefix_str(&expected_dst_canon).as_ref(),
                fold_case,
            ),
            "sidecar canonical_path must rewrite favourite to canon_dst: {:?}",
            after3.entries
        );
    }

    #[cfg(unix)]
    fn setup_unchanged_symlink_star(
        dir: &std::path::Path,
    ) -> (Paths, std::path::PathBuf, String, String) {
        let home = dir.join("home");
        let x = home.join("data-x");
        std::fs::create_dir_all(&x).unwrap();
        std::fs::write(x.join("a.md"), b"x").unwrap();
        std::os::unix::fs::symlink(&x, home.join("link")).unwrap();
        let paths = Paths::under(dir.join("legion")).with_home(&home);
        let target = paths.config_file(FavoritesFile::FILE);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let mut favs = FavoritesFile::default();
        let id = favorite_id("tower", "~/link/a.md");
        let mut rec = sample_record("a", "2026-01-10T10:00:00.000Z", "tower");
        rec.machine = "tower".to_owned();
        rec.path = "~/link/a.md".to_owned();
        favs.entries.insert(id.clone(), rec.clone());
        write_favorites_atomically(&target, &favs.to_toml_string()).unwrap();
        crate::fav_identity::record_entry_blocking(&paths, &id, &rec, &home.join("link/a.md"));
        (
            paths,
            home,
            id,
            x.join("a.md").to_string_lossy().into_owned(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_canonical_cache_matches_unchanged_symlink_remove() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, _home, id, x_a) = setup_unchanged_symlink_star(dir.path());
        std::fs::remove_file(&x_a).unwrap();
        let r = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Removed {
                path: x_a,
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(r.removed, 1);
        let after = load_favorites(&paths).unwrap();
        assert!(
            !after.entries.contains_key(&id),
            "unchanged symlink star must be tombstoned via verified canonical cache"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_canonical_cache_matches_unchanged_symlink_move() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, home, id, x_a) = setup_unchanged_symlink_star(dir.path());
        let x_b = home.join("data-x/b.md");
        std::fs::rename(&x_a, &x_b).unwrap();
        let r = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: x_a,
                to: x_b.to_string_lossy().into_owned(),
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(r.moved, 1);
        assert_eq!(r.rewritten_ids.len(), 1);
        let (old_id, new_id) = &r.rewritten_ids[0];
        assert_eq!(old_id, &id);
        let after = load_favorites(&paths).unwrap();
        assert!(!after.entries.contains_key(&id));
        let rewritten = after
            .entries
            .get(new_id)
            .expect("unchanged symlink star must be rewritten via verified canonical cache");
        let home_str = paths.home().map(|p| p.to_string_lossy().into_owned());
        let fold_case = volume_case_insensitive(&x_b.to_string_lossy(), home_str.as_deref());
        let actual_expanded = expand_tilde_with_home(&rewritten.path, home_str.as_deref());
        let actual_canon =
            canonicalize_existing_ancestor(&actual_expanded).unwrap_or(actual_expanded);
        let expected_canon = canonicalize_existing_ancestor(&x_b.to_string_lossy())
            .unwrap_or_else(|| x_b.to_string_lossy().into_owned());
        assert_eq!(
            normalize_path_for_match(&actual_canon, fold_case),
            normalize_path_for_match(&expected_canon, fold_case)
        );
    }

    #[cfg(unix)]
    fn setup_retargeted_symlink_star(
        dir: &std::path::Path,
    ) -> (Paths, std::path::PathBuf, String, String) {
        let home = dir.join("home");
        let x = home.join("data-x");
        let y = home.join("data-y");
        std::fs::create_dir_all(&x).unwrap();
        std::fs::create_dir_all(&y).unwrap();
        std::fs::write(x.join("a.md"), b"x").unwrap();
        std::fs::write(y.join("a.md"), b"y").unwrap();
        std::os::unix::fs::symlink(&x, home.join("link")).unwrap();
        let paths = Paths::under(dir.join("legion")).with_home(&home);
        let target = paths.config_file(FavoritesFile::FILE);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let mut favs = FavoritesFile::default();
        let id = favorite_id("tower", "~/link/a.md");
        let mut rec = sample_record("a", "2026-01-10T10:00:00.000Z", "tower");
        rec.machine = "tower".to_owned();
        rec.path = "~/link/a.md".to_owned();
        favs.entries.insert(id.clone(), rec.clone());
        write_favorites_atomically(&target, &favs.to_toml_string()).unwrap();
        // Capture identity while `~/link` points to `data-x`.
        crate::fav_identity::record_entry_blocking(&paths, &id, &rec, &home.join("link/a.md"));
        // Retarget `~/link` -> `data-y` where `a.md` is a different live file.
        std::fs::remove_file(home.join("link")).unwrap();
        std::os::unix::fs::symlink(&y, home.join("link")).unwrap();
        (
            paths,
            home,
            id,
            x.join("a.md").to_string_lossy().into_owned(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn stale_canonical_cache_does_not_tombstone_live_retargeted_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, _home, id, x_a) = setup_retargeted_symlink_star(dir.path());
        std::fs::remove_file(&x_a).unwrap();
        let r = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Removed {
                path: x_a,
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(r.removed, 0);
        let after = load_favorites(&paths).unwrap();
        assert!(
            after.entries.contains_key(&id),
            "stale canonical_path cache must not tombstone a live retargeted symlink star"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stale_canonical_cache_does_not_move_live_retargeted_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, home, id, x_a) = setup_retargeted_symlink_star(dir.path());
        let x_b = home.join("data-x/b.md");
        std::fs::rename(&x_a, &x_b).unwrap();
        let r = apply_path_change_blocking(
            &paths,
            "tower",
            PathChange::Moved {
                from: x_a,
                to: x_b.to_string_lossy().into_owned(),
                is_dir: false,
            },
        )
        .unwrap();
        assert_eq!(r.moved, 0);
        let after = load_favorites(&paths).unwrap();
        assert!(
            after.entries.contains_key(&id),
            "stale canonical_path cache must not move a live retargeted symlink star"
        );
    }

    #[tokio::test]
    async fn fav_list_hides_denied_local_secrets_and_captures_identities_while_debounced() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let notes = home.join("notes");
        let ssh_dir = home.join(".ssh");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        std::fs::write(
            paths.config_file("policy.toml"),
            r#"default = "owner"

[roles.observer_unconfined]
allow = ["effect:read"]

[roles.observer_home]
allow = ["effect:read"]
paths = ["~/**"]

[principals."phone:unconfined"]
role = "observer_unconfined"

[principals."phone:home"]
role = "observer_home"
"#,
        )
        .unwrap();

        let live_file = notes.join("plan.md");
        let secret_file = ssh_dir.join("id_backup");
        std::fs::write(&live_file, b"ok").unwrap();
        std::fs::write(&secret_file, b"secret").unwrap();

        let t1 = "2026-01-10T10:00:00.000Z";
        let mut favs = FavoritesFile::default();

        let id_live = favorite_id("tower", &live_file.to_string_lossy());
        let mut rec_live = sample_record("live", t1, "tower");
        rec_live.machine = "tower".to_owned();
        rec_live.path = live_file.to_string_lossy().into_owned();
        favs.entries.insert(id_live.clone(), rec_live);

        let id_secret = favorite_id("tower", &secret_file.to_string_lossy());
        let mut rec_secret = sample_record("secret", t1, "tower");
        rec_secret.machine = "tower".to_owned();
        rec_secret.path = secret_file.to_string_lossy().into_owned();
        favs.entries.insert(id_secret, rec_secret);

        let missing_note = notes.join("missing.md");
        let id_missing = favorite_id("tower", &missing_note.to_string_lossy());
        let mut rec_missing = sample_record("missing", t1, "tower");
        rec_missing.machine = "tower".to_owned();
        rec_missing.path = missing_note.to_string_lossy().into_owned();
        favs.entries.insert(id_missing, rec_missing);

        write_favorites_atomically(
            &paths.config_file(FavoritesFile::FILE),
            &favs.to_toml_string(),
        )
        .unwrap();

        // Pre-stamp `last_pass_unix_ms` to now so `maybe_refresh_for_list` is debounced (60 s),
        // proving `fav.list` captures `id_live` directly via `record_uncaptured_entries_blocking`
        // (kills U1).
        let sc = crate::fav_identity::IdentitySidecar {
            last_pass_unix_ms: Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
            ),
            ..Default::default()
        };
        crate::fav_identity::save_sidecar(&paths, &sc).unwrap();

        let mut reg = Registry::new();
        register(&mut reg);
        let node = Node::new(paths.clone(), reg);

        // N4: Unconfined non-admin role must NOT see ~/.ssh/id_backup, but MUST see live + missing.
        let mut call_unconfined = Call::new(Door::Cli, "fav.list", json!({}));
        call_unconfined.as_principal = Some("phone:unconfined".to_owned());
        let list_unconfined = node.call(call_unconfined).await.unwrap();
        let paths_unconfined: Vec<&str> = list_unconfined["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["path"].as_str())
            .collect();
        assert!(
            !paths_unconfined.iter().any(|p| p.contains("id_backup")),
            "unconfined non-admin role must not see secret favourite: {paths_unconfined:?}"
        );
        assert!(
            paths_unconfined.iter().any(|p| p.ends_with("plan.md")),
            "unconfined non-admin role must still see normal favourite: {paths_unconfined:?}"
        );
        assert!(
            paths_unconfined.iter().any(|p| p.ends_with("missing.md")),
            "unconfined non-admin role must still see missing normal favourite: {paths_unconfined:?}"
        );

        // N4: Confined role (`paths = ["~/**"]`) must ALSO not see ~/.ssh/id_backup.
        let mut call_home = Call::new(Door::Cli, "fav.list", json!({}));
        call_home.as_principal = Some("phone:home".to_owned());
        let list_home = node.call(call_home).await.unwrap();
        let paths_home: Vec<&str> = list_home["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["path"].as_str())
            .collect();
        assert!(
            !paths_home.iter().any(|p| p.contains("id_backup")),
            "confined ~/** role must not see secret favourite: {paths_home:?}"
        );

        // U1: Even though `maybe_refresh_for_list` was debounced, `fav.list` captured `id_live`.
        let sidecar_after = crate::fav_identity::load_sidecar(&paths);
        assert!(
            sidecar_after.entries.contains_key(&id_live),
            "fav.list must capture uncaptured local favourite identity even while debounced"
        );
    }
}

//! Configuration files: strict TOML, read again whenever they change.
//!
//! A missing file is its document's default. A file that does not parse is an error naming the file
//! and the line, never a quiet fall back to the default: for `policy.toml` the default is "the owner
//! may do anything", and a typo must not grant that. For the same reason a file that is there but
//! says nothing is refused unless its document allows it, and every configuration file is written
//! with [`write_atomically`], so a reader never sees one half written.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use legion_os::open_regular::{OpenRegularError, open_regular_read};
use legion_proto::{ErrorBody, ErrorCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

mod power;

pub use power::{BootTarget, BusyConfig, BusyProbe, DEFAULT_PROBE_S, LONGEST_PROBE_S, PowerConfig};

/// A configuration file with a fixed name in the configuration directory.
///
/// Every document refuses keys it does not know (`#[serde(deny_unknown_fields)]`), so a misspelt
/// key is an error rather than a setting that silently does nothing. A later milestone adds a
/// document by defining its type, implementing this trait, and registering it with
/// [`Registry::add_document`](crate::Registry::add_document) so `meta.doctor` checks it.
pub trait Document: DeserializeOwned + Default + Send + Sync + 'static {
    /// The file's name, such as `policy.toml`.
    const FILE: &'static str;

    /// Checks what the types alone cannot, such as one table naming a key of another. The message
    /// names the key; the file's name is added by the caller.
    fn validate(&self) -> Result<(), String> {
        Ok(())
    }

    /// Whether a file that exists but says nothing (it is empty, or holds only whitespace and
    /// comments) reads as the default. Off unless a document turns it on: a file being rewritten
    /// in place can read as empty for a moment, and where the default allows more than a written
    /// file would, as with `policy.toml`, that moment must not widen access. A document whose
    /// default grants nothing, such as `node.toml`, can turn it on.
    const EMPTY_IS_DEFAULT: bool = false;
}

/// Reads documents from one directory and keeps each until its file's bytes change.
///
/// Comparing bytes rather than modification times costs one small read per call and cannot miss
/// an edit made within the same second, or one that kept the size.
pub struct ConfigStore {
    dir: PathBuf,
    cache: Mutex<HashMap<&'static str, Cached>>,
}

struct Cached {
    bytes: Option<Vec<u8>>,
    value: Arc<dyn Any + Send + Sync>,
}

impl ConfigStore {
    /// A store over the files in `dir`, which may not exist.
    pub fn new(dir: impl Into<PathBuf>) -> ConfigStore {
        ConfigStore {
            dir: dir.into(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// The directory the files are read from.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where a document's file is.
    pub fn path_of<D: Document>(&self) -> PathBuf {
        self.dir.join(D::FILE)
    }

    /// The document as its file says now: the default when the file is missing, an error naming
    /// the file and the line when it does not parse or, unless the document allows it, says
    /// nothing.
    pub fn get<D: Document>(&self) -> Result<Arc<D>, ErrorBody> {
        let path = self.path_of::<D>();
        let bytes = read_regular_file(&path)?;

        // A poisoned lock means another call panicked while holding it; the cache is still a
        // plain map, so carry on with it rather than spreading the panic.
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache.get(D::FILE)
            && cached.bytes == bytes
            && let Ok(value) = Arc::clone(&cached.value).downcast::<D>()
        {
            return Ok(value);
        }

        let value = Arc::new(match &bytes {
            None => D::default(),
            Some(bytes) => parse::<D>(&path, bytes)?,
        });
        cache.insert(
            D::FILE,
            Cached {
                bytes,
                value: Arc::clone(&value) as Arc<dyn Any + Send + Sync>,
            },
        );
        Ok(value)
    }

    /// Replaces a document's file with `text`, creating the directory if need be.
    ///
    /// The text is parsed first and refused, with the line, if it would not be read back, so a
    /// tool that edits configuration can never leave a file that fails every later call. The file
    /// is replaced with [`write_atomically`]. It blocks, so async code calls it from
    /// `spawn_blocking`.
    pub fn write<D: Document>(&self, text: &str) -> Result<(), ErrorBody> {
        let path = self.path_of::<D>();
        parse::<D>(&path, text.as_bytes())?;
        std::fs::create_dir_all(&self.dir)
            .and_then(|()| write_atomically(&path, text.as_bytes()))
            .map_err(|error| {
                ErrorBody::new(
                    ErrorCode::Failed,
                    format!("{} cannot be written: {error}.", path.display()),
                )
                .with_hint(
                    "Make the configuration directory writable by the account legion runs as.",
                )
            })
    }
}

/// Reads a configuration file non-blockingly after verifying it is a regular file, so a FIFO,
/// socket, device node, or directory returns a clear error instead of hanging.
///
/// Returns `Ok(None)` when `path` does not exist.
pub fn read_regular_file(path: &Path) -> Result<Option<Vec<u8>>, ErrorBody> {
    let (mut file, _meta) = match open_regular_read(path) {
        Ok(opened) => opened,
        Err(OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(OpenRegularError::IsDirectory) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("{} is a directory, not a regular file.", path.display()),
            )
            .with_hint("Replace it with a regular TOML file."));
        }
        Err(OpenRegularError::NotRegularFile) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "{} is not a regular file (for example a FIFO, socket, or device).",
                    path.display()
                ),
            )
            .with_hint("Replace it with a regular TOML file."));
        }
        Err(OpenRegularError::Io(error)) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be read: {error}.", path.display()),
            )
            .with_hint("Make the file readable by the account legion runs as."));
        }
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} cannot be read: {error}.", path.display()),
        )
        .with_hint("Make the file readable by the account legion runs as.")
    })?;
    Ok(Some(bytes))
}

/// How long replacing a file keeps trying while something holds it open. On Windows an indexer or
/// a virus scanner that has the file open makes a rename fail for a moment; anywhere else a failed
/// rename has failed for good.
const REPLACE_PATIENCE: Duration = Duration::from_secs(3);

/// Writes a file so that a reader at the same moment sees the old file or the new one, never part of
/// either, and a crash leaves one of the two: the bytes go to a temporary file beside it, are
/// flushed to disk, and the temporary file is renamed over the old one, keeping its permissions.
///
/// Every configuration file the workspace writes goes through here. It blocks, retrying a rename
/// on Windows for a few seconds, so async code calls it from `spawn_blocking`.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut temporary = tempfile::Builder::new()
        .prefix(&format!(".{name}."))
        .suffix(".tmp")
        .tempfile_in(dir)?;
    temporary.write_all(bytes)?;
    match std::fs::metadata(path) {
        Ok(old) => temporary.as_file().set_permissions(old.permissions())?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if must_reach_disk() {
        temporary.as_file().sync_all()?;
    }
    let started = Instant::now();
    let mut pause = Duration::from_millis(10);
    loop {
        match temporary.persist(path) {
            Ok(_) => return Ok(()),
            Err(error)
                if cfg!(windows)
                    && error.error.kind() == io::ErrorKind::PermissionDenied
                    && started.elapsed() < REPLACE_PATIENCE =>
            {
                temporary = error.file;
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(250));
            }
            // Dropping the temporary file removes it.
            Err(error) => return Err(error.error),
        }
    }
}

impl fmt::Debug for ConfigStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigStore")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// Whether [`write_atomically`] waits for the disk: always, but in a test that asked it not to.
pub(crate) fn must_reach_disk() -> bool {
    #[cfg(feature = "testing")]
    let skipping = testing::skipping();
    #[cfg(not(feature = "testing"))]
    let skipping = false;
    !skipping
}

/// Lets a test write without waiting for the disk.
///
/// A flush protects against a power loss, which no test here causes, and takes some 20 ms on a
/// hosted Windows runner: a test that writes hundreds of times waits for little else.
#[cfg(feature = "testing")]
pub mod testing {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SKIPS: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn skipping() -> bool {
        SKIPS.load(Ordering::Relaxed) > 0
    }

    /// While it lives, no thread of this process waits for the disk in
    /// [`write_atomically`](super::write_atomically). Every thread, as the tools write from
    /// `spawn_blocking`.
    #[must_use = "flushes are skipped only while the guard lives"]
    #[derive(Debug)]
    pub struct SkipDiskFlushes(());

    /// Stops this process from waiting for the disk until the guard is dropped.
    pub fn skip_disk_flushes() -> SkipDiskFlushes {
        SKIPS.fetch_add(1, Ordering::Relaxed);
        SkipDiskFlushes(())
    }

    impl Drop for SkipDiskFlushes {
        fn drop(&mut self) {
            SKIPS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Parses a document's text, naming `path` and the line in any error.
pub fn parse<D: Document>(path: &Path, bytes: &[u8]) -> Result<D, ErrorBody> {
    let fix_hint = "Fix the file. Until it parses, every call that needs it fails rather than using a default.";
    let text = std::str::from_utf8(bytes).map_err(|error| {
        let line = line_and_column(bytes, error.valid_up_to()).0;
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} is not UTF-8 text (line {line}).", path.display()),
        )
        .with_hint(fix_hint)
        .with_details(json!({"file": path, "line": line}))
    })?;
    let document: D = toml::from_str(text).map_err(|error| {
        let message = error.message().trim_end_matches('.').to_owned();
        match error.span() {
            Some(span) => {
                let (line, column) = line_and_column(bytes, span.start);
                ErrorBody::new(
                    ErrorCode::Failed,
                    format!(
                        "{} does not parse at line {line}: {message}.",
                        path.display()
                    ),
                )
                .with_hint(fix_hint)
                .with_details(json!({"file": path, "line": line, "column": column}))
            }
            None => ErrorBody::new(
                ErrorCode::Failed,
                format!("{} does not parse: {message}.", path.display()),
            )
            .with_hint(fix_hint)
            .with_details(json!({"file": path})),
        }
    })?;
    if !D::EMPTY_IS_DEFAULT && says_nothing(text) {
        let file = path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        return Err(ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "{} is there but says nothing, and it is refused rather than read as the defaults.",
                path.display()
            ),
        )
        .with_hint(format!(
            "Delete {file} to get its defaults, or write what it should say into it; a file caught half way through being rewritten reads like this, so write it whole and rename it into place."
        ))
        .with_details(json!({"file": path})));
    }
    document.validate().map_err(|message| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{}: {}.", path.display(), message.trim_end_matches('.')),
        )
        .with_hint(fix_hint)
        .with_details(json!({"file": path}))
    })?;
    Ok(document)
}

/// Whether `text`, which parsed as TOML, holds only blank lines and comments. Every key and every
/// table starts a line of its own, so the lines tell without parsing the document a second time.
fn says_nothing(text: &str) -> bool {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .lines()
        .map(str::trim_start)
        .all(|line| line.is_empty() || line.starts_with('#'))
}

/// Parses arbitrary TOML bytes into `T`, returning `(message, Some(1-based line))` on UTF-8 or
/// TOML syntax/type errors. Useful for per-item configuration files (such as `tools.d/*.toml`)
/// that are skipped individually rather than failing the whole node.
pub fn parse_toml_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, (String, Option<usize>)> {
    let text = std::str::from_utf8(bytes).map_err(|error| {
        let line = line_and_column(bytes, error.valid_up_to()).0;
        ("file is not UTF-8 text".to_owned(), Some(line))
    })?;
    toml::from_str(text).map_err(|error| {
        let message = error.message().trim_end_matches('.').to_owned();
        let line = error
            .span()
            .map(|span| line_and_column(bytes, span.start).0);
        (message, line)
    })
}

/// The 1-based line and column of a byte offset.
fn line_and_column(bytes: &[u8], offset: usize) -> (usize, usize) {
    let before = bytes.get(..offset).unwrap_or(bytes);
    let line = before.iter().filter(|byte| **byte == b'\n').count() + 1;
    let line_start = before
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    let column = String::from_utf8_lossy(&before[line_start..])
        .chars()
        .count()
        + 1;
    (line, column)
}

/// `node.toml`: what this node calls itself and node-wide settings, including what keeps the
/// machine busy and how it sleeps and restarts (see [`BusyConfig`], [`PowerConfig`] and
/// [`BootTarget`]).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeFile {
    /// The node's name; the host name when absent.
    #[serde(default)]
    pub name: Option<NodeName>,
    /// Settings for the `svc` tool family.
    #[serde(default)]
    pub svc: SvcConfig,
    /// Settings for `legion serve`.
    #[serde(default)]
    pub serve: ServeConfig,
    /// `[devices]`: settings for paired remote devices (`device.*` and `legion gate --enrol`).
    #[serde(default)]
    pub devices: DevicesConfig,
    /// `[ssh]`: how this node connects to other machines.
    #[serde(default)]
    pub ssh: SshConfig,
    /// Which system of this machine this is, such as `linux` or `windows`. `hello` reports it, so
    /// a machine that was restarted into another system says which one answered.
    #[serde(default)]
    pub system: Option<NodeName>,
    /// What keeps this machine busy; absent leaves it unmonitored, which blocks unattended power
    /// changes.
    #[serde(default)]
    pub busy: Option<BusyConfig>,
    /// `[power]`: how this machine sleeps and whether system actions use `sudo`.
    #[serde(default)]
    pub power: PowerConfig,
    /// `[boot.<name>]`: the systems this machine can restart into, by name.
    #[serde(default)]
    pub boot: BTreeMap<String, BootTarget>,
}

/// The `[serve]` table of `node.toml`: what `legion serve` accepts besides this machine itself.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServeConfig {
    /// Browser pages allowed to call this API, by origin (`https://app.example.net`). Their
    /// requests are answered with the CORS headers that let the page read the answer, and their
    /// preflights without a token. A request from any other page is refused, so a site open in a
    /// browser on this machine cannot use the server.
    #[serde(default)]
    pub origins: Vec<String>,
    /// Host names the server answers to besides loopback, such as the name Tailscale Serve
    /// publishes it under (`tower.example.ts.net`, or `tower.example.ts.net:8443` for one port).
    /// Any other `Host` is refused, which is what stops a DNS rebinding page from reaching it.
    #[serde(default)]
    pub hosts: Vec<String>,
    /// Whether `legion serve` serves the built-in web interface at `/`. Enabled by default; set
    /// `ui = false` to serve only the HTTP API and MCP endpoints.
    #[serde(default = "default_true")]
    pub ui: bool,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            origins: Vec::new(),
            hosts: Vec::new(),
            ui: true,
        }
    }
}

fn default_true() -> bool {
    true
}

/// The `[ssh]` table of `node.toml`: how this node connects to other machines.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshConfig {
    /// Whether calls that follow each other use one SSH connection on Linux and macOS. Enabled by
    /// default; set `reuse = false` to connect anew for every `legion` process, for example so
    /// that a hardware key asks for a touch each time.
    #[serde(default = "default_true")]
    pub reuse: bool,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self { reuse: true }
    }
}

/// The `[devices]` table of `node.toml`: where paired devices' SSH keys, host keys, and direct
/// SSH endpoint settings are configured.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicesConfig {
    /// Override for the `authorized_keys` file that `device.*` and `legion gate --enrol` read and
    /// edit. Must be an absolute path or start with `~/`. When absent, defaults to
    /// `~/.ssh/authorized_keys` (or `%ProgramData%\ssh\administrators_authorized_keys` on Windows
    /// when the account is in the Administrators group and sshd uses it).
    #[serde(default)]
    pub authorized_keys: Option<String>,
    /// Optional explicit list of sshd public host key files (`.pub`) to read instead of the
    /// system default (`/etc/ssh/ssh_host_*_key.pub` on Unix, `%ProgramData%\ssh\ssh_host_*_key.pub`
    /// on Windows). Useful for non-standard sshd setups and tests.
    #[serde(default)]
    pub host_keys: Vec<String>,
    /// Optional explicit host names or IP addresses reported by `device.endpoint` and
    /// `device.invite` (when no `host` argument is given), overriding automatic Tailscale/hostname
    /// detection.
    #[serde(default)]
    pub hosts: Vec<String>,
    /// Optional SSH port reported by `device.endpoint` and `device.invite` (when no `port`
    /// argument is given). Defaults to 22 when absent.
    #[serde(default)]
    pub port: Option<u16>,
    /// Optional OS account name reported by `device.endpoint` and `device.invite` (when no `user`
    /// argument is given). Defaults to the account legion runs as.
    #[serde(default)]
    pub user: Option<String>,
}

/// The `[svc]` table of `node.toml`: how the node controls system services.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SvcConfig {
    /// Whether system-scope `svc.start`, `svc.stop` and `svc.restart` on Unix run through
    /// `sudo -n`. Defaults to `false` so the node never escalates privileges on its own; enabling
    /// it lets any principal allowed those tools control system services as root via
    /// non-interactive sudoers rules.
    #[serde(default)]
    pub sudo: bool,
}

impl Document for NodeFile {
    const FILE: &'static str = "node.toml";
    // Its default is the host's name, which grants nothing.
    const EMPTY_IS_DEFAULT: bool = true;

    fn validate(&self) -> Result<(), String> {
        validate_devices(&self.devices)?;
        power::validate(self.busy.as_ref(), &self.power, &self.boot)
    }
}

fn validate_devices(devices: &DevicesConfig) -> Result<(), String> {
    if let Some(path) = &devices.authorized_keys {
        validate_device_file_path("devices.authorized_keys", path)?;
    }
    for (index, path) in devices.host_keys.iter().enumerate() {
        validate_device_file_path(&format!("devices.host_keys[{index}]"), path)?;
    }
    for (index, host) in devices.hosts.iter().enumerate() {
        if host.trim().is_empty()
            || host.len() > 255
            || host.starts_with('-')
            || host.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(format!(
                "devices.hosts[{index}] ({host:?}) is not a valid host name or IP address"
            ));
        }
    }
    if let Some(0) = devices.port {
        return Err("devices.port must be between 1 and 65535".to_owned());
    }
    if let Some(user) = &devices.user
        && (user.is_empty()
            || user.len() > 128
            || user.starts_with('-')
            || user.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err(format!(
            "devices.user ({user:?}) is not a valid SSH user name"
        ));
    }
    Ok(())
}

fn validate_device_file_path(field: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{field} must not contain control characters"));
    }
    let is_tilde_file = value.starts_with("~/") || value.starts_with("~\\");
    let is_unix_abs = value.starts_with('/');
    let is_win_abs = value.len() >= 3
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value.as_bytes()[1] == b':'
        && matches!(value.as_bytes()[2], b'\\' | b'/');
    if !(is_tilde_file || is_unix_abs || is_win_abs || Path::new(value).is_absolute()) {
        return Err(format!("{field} must be an absolute path or start with ~/"));
    }
    Ok(())
}

impl NodeFile {
    /// The name the file gives, or the one the host name makes.
    pub fn name_or_host(&self) -> NodeName {
        self.name.clone().unwrap_or_else(NodeName::from_host)
    }
}

/// Outcome of planning a `name = "<fleet name>"` insertion into `node.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InsertNodeName {
    /// The file did not exist or had no `name`; write these exact bytes (keeping any prior content
    /// byte for byte after the inserted `name` line).
    Write(Vec<u8>),
    /// The file already explicitly sets `name` to the requested name; nothing to write.
    AlreadyMatches,
    /// The file already explicitly sets a different `name`; leave it untouched.
    ExplicitMismatch(NodeName),
}

/// Plans inserting `name = "<target>"` into `node.toml` while keeping every existing byte verbatim.
///
/// Refuses to modify a file that does not parse as a valid [`NodeFile`] or that already declares a
/// different explicit `name`.
pub fn insert_node_name(
    existing: Option<&[u8]>,
    path: &Path,
    target: &NodeName,
) -> Result<InsertNodeName, ErrorBody> {
    let Some(bytes) = existing else {
        let content = format!("name = \"{}\"\n", target.as_str()).into_bytes();
        parse::<NodeFile>(path, &content)?;
        return Ok(InsertNodeName::Write(content));
    };

    let parsed = parse::<NodeFile>(path, bytes)?;
    if let Some(current) = parsed.name {
        if current == *target {
            return Ok(InsertNodeName::AlreadyMatches);
        }
        return Ok(InsertNodeName::ExplicitMismatch(current));
    }

    let text = std::str::from_utf8(bytes).map_err(|error| {
        let line = line_and_column(bytes, error.valid_up_to()).0;
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} is not UTF-8 text (line {line}).", path.display()),
        )
    })?;
    const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
    let (bom, body) = match bytes.strip_prefix(UTF8_BOM) {
        Some(rest) => (UTF8_BOM, rest),
        None => (&[][..], bytes),
    };
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let prefix = format!("name = \"{}\"{eol}", target.as_str());
    let mut updated = Vec::with_capacity(bom.len() + prefix.len() + body.len());
    updated.extend_from_slice(bom);
    updated.extend_from_slice(prefix.as_bytes());
    updated.extend_from_slice(body);

    let reparsed = parse::<NodeFile>(path, &updated)?;
    if reparsed.name.as_ref() != Some(target) {
        return Err(ErrorBody::new(
            ErrorCode::Internal,
            format!(
                "Inserting name = {:?} into {} did not parse back with that name.",
                target.as_str(),
                path.display()
            ),
        ));
    }
    Ok(InsertNodeName::Write(updated))
}

/// The longest a node's name may be: what a DNS label may be, so a name can also be a host's.
const LONGEST_NAME: usize = 63;

/// A node's name: lower-case letters, digits, `-` and `_`, starting with a letter or digit. Not
/// `all`, which an `on` uses to mean every machine.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct NodeName(String);

impl NodeName {
    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The name the host name gives: lower-cased, without its domain, anything else a name cannot
    /// hold turned into `-`, and cut to the length a name may have.
    pub fn from_host() -> NodeName {
        NodeName::from_host_name(&gethostname::gethostname().to_string_lossy())
    }

    /// [`NodeName::from_host`] for a given host name.
    pub fn from_host_name(host: &str) -> NodeName {
        let short = host.split('.').next().unwrap_or_default().to_lowercase();
        let cleaned: String = short
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let separator = |c| c == '-' || c == '_';
        let trimmed = cleaned.trim_matches(separator);
        // Every character is ASCII by now, so any byte is a place to cut.
        let trimmed = trimmed
            .get(..LONGEST_NAME)
            .unwrap_or(trimmed)
            .trim_end_matches(separator);
        match trimmed {
            "" | "all" => NodeName("localhost".to_owned()),
            name => NodeName(name.to_owned()),
        }
    }
}

impl fmt::Display for NodeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for NodeName {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let starts_well = name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        let rest_fits = name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if name == "all" {
            Err("`all` means every machine and cannot be a node's name".to_owned())
        } else if !starts_well || !rest_fits || name.len() > LONGEST_NAME {
            Err(format!(
                "{name:?} is not a node name: use lower-case letters, digits, - and _, starting with a letter or digit"
            ))
        } else {
            Ok(NodeName(name))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, PartialEq, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Sample {
        #[serde(default)]
        colour: String,
        #[serde(default)]
        size: u32,
    }

    impl Document for Sample {
        const FILE: &'static str = "sample.toml";

        fn validate(&self) -> Result<(), String> {
            if self.size > 10 {
                Err("size is at most 10".to_owned())
            } else {
                Ok(())
            }
        }
    }

    fn store() -> (tempfile::TempDir, ConfigStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path());
        (dir, store)
    }

    #[test]
    fn a_missing_file_is_the_default_and_so_is_a_missing_directory() {
        let (_dir, store) = store();
        assert_eq!(*store.get::<Sample>().unwrap(), Sample::default());
        let nowhere = ConfigStore::new(std::env::temp_dir().join("legion-no-such-dir-at-all"));
        assert_eq!(*nowhere.get::<Sample>().unwrap(), Sample::default());
    }

    #[test]
    fn a_file_that_does_not_parse_names_itself_and_the_line() {
        let (dir, store) = store();
        std::fs::write(
            dir.path().join("sample.toml"),
            "colour = \"red\"\nsize = \"big\"\n",
        )
        .unwrap();
        let error = store.get::<Sample>().unwrap_err();
        assert_eq!(error.code, ErrorCode::Failed);
        assert!(error.message.contains("sample.toml"), "{}", error.message);
        assert!(error.message.contains("line 2"), "{}", error.message);
        assert_eq!(
            error.details.as_ref().and_then(|d| d.get("line")),
            Some(&json!(2))
        );
    }

    #[test]
    fn an_unknown_key_is_an_error_not_a_setting_that_does_nothing() {
        let (dir, store) = store();
        std::fs::write(dir.path().join("sample.toml"), "\ncolor = \"red\"\n").unwrap();
        let error = store.get::<Sample>().unwrap_err();
        assert!(error.message.contains("line 2"), "{}", error.message);
        assert!(error.message.contains("color"), "{}", error.message);
    }

    #[test]
    fn validation_failures_name_the_file() {
        let (dir, store) = store();
        std::fs::write(dir.path().join("sample.toml"), "size = 11\n").unwrap();
        let error = store.get::<Sample>().unwrap_err();
        assert!(error.message.contains("sample.toml"), "{}", error.message);
        assert!(
            error.message.contains("size is at most 10"),
            "{}",
            error.message
        );
    }

    #[test]
    fn an_edit_is_seen_on_the_next_read_even_at_the_same_size() {
        let (dir, store) = store();
        let file = dir.path().join("sample.toml");
        std::fs::write(&file, "colour = \"red\"\n").unwrap();
        assert_eq!(store.get::<Sample>().unwrap().colour, "red");
        std::fs::write(&file, "colour = \"tan\"\n").unwrap();
        assert_eq!(store.get::<Sample>().unwrap().colour, "tan");
        std::fs::remove_file(&file).unwrap();
        assert_eq!(store.get::<Sample>().unwrap().colour, "");
    }

    #[test]
    fn a_document_says_nothing_exactly_when_it_parses_to_no_keys() {
        for text in [
            "",
            "\n\n",
            " \t",
            "# a comment",
            "\u{feff}# a comment\r\n\r\n",
            "\t # one\n#two = 2\n",
            "a = 1",
            "\u{feff}a = 1",
            "\n  a = 1 # one",
            "[a]",
            "# above\n[[a]]\n",
            "a = \"\"\"\n# not a comment\n\"\"\"",
        ] {
            let table: toml::Table = toml::from_str(text).unwrap();
            assert_eq!(says_nothing(text), table.is_empty(), "{text:?}");
        }
    }

    #[test]
    fn a_file_that_says_nothing_is_refused_unless_its_document_allows_it() {
        let (dir, store) = store();
        for nothing in ["", "  \n\r\n", "# colour = \"red\"\n"] {
            std::fs::write(dir.path().join("sample.toml"), nothing).unwrap();
            let error = store.get::<Sample>().unwrap_err();
            assert_eq!(error.code, ErrorCode::Failed);
            assert!(error.message.contains("sample.toml"), "{}", error.message);
            assert!(
                error
                    .hint
                    .as_deref()
                    .is_some_and(|hint| hint.starts_with("Delete sample.toml")),
                "{error:?}"
            );
            std::fs::write(dir.path().join("node.toml"), nothing).unwrap();
            assert!(store.get::<NodeFile>().unwrap().name.is_none());
        }
    }

    #[cfg(feature = "testing")]
    #[test]
    fn writes_wait_for_the_disk_unless_a_test_asks_otherwise() {
        assert!(must_reach_disk());
        {
            let _outer = testing::skip_disk_flushes();
            drop(testing::skip_disk_flushes());
            assert!(!must_reach_disk(), "the outer guard still lives");
        }
        assert!(must_reach_disk());
    }

    #[test]
    fn writing_atomically_replaces_the_whole_file_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy.toml");
        write_atomically(&file, b"first").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"first");
        write_atomically(&file, b"second, longer").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"second, longer");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["policy.toml"]);
        assert!(write_atomically(&dir.path().join("no").join("such.toml"), b"x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn writing_atomically_keeps_the_permissions_of_the_file_it_replaces() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fleet.toml");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        write_atomically(&file, b"new").unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }

    #[test]
    fn a_store_writes_only_what_it_would_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config"));
        let error = store.write::<Sample>("size = 11\n").unwrap_err();
        assert!(
            error.message.contains("size is at most 10"),
            "{}",
            error.message
        );
        assert!(store.write::<Sample>("").is_err());
        assert!(!store.path_of::<Sample>().exists());
        store.write::<Sample>("colour = \"red\"\n").unwrap();
        assert_eq!(store.get::<Sample>().unwrap().colour, "red");
    }

    #[test]
    fn node_names_are_strict_in_the_file_and_forgiving_from_the_host() {
        assert!(NodeName::try_from("tower".to_owned()).is_ok());
        assert!(NodeName::try_from("old-box_2".to_owned()).is_ok());
        assert!(NodeName::try_from("Tower".to_owned()).is_err());
        assert!(NodeName::try_from("all".to_owned()).is_err());
        assert!(NodeName::try_from(String::new()).is_err());
        assert!(NodeName::try_from("-x".to_owned()).is_err());
        assert_eq!(
            NodeName::from_host_name("Tower.example.net").as_str(),
            "tower"
        );
        assert_eq!(
            NodeName::from_host_name("Me's Laptop").as_str(),
            "me-s-laptop"
        );
        assert_eq!(NodeName::from_host_name("").as_str(), "localhost");
        assert_eq!(NodeName::from_host_name("ALL").as_str(), "localhost");
    }

    #[test]
    fn a_long_host_name_makes_a_name_the_file_would_accept() {
        let long = NodeName::from_host_name(&"x".repeat(80));
        assert_eq!(long.as_str(), "x".repeat(63));
        assert!(NodeName::try_from(long.as_str().to_owned()).is_ok());
        // Cut where it ends in a separator, the separator goes too.
        let cut = format!("{}-{}", "a".repeat(62), "b".repeat(17));
        assert_eq!(NodeName::from_host_name(&cut).as_str(), "a".repeat(62));
    }

    #[test]
    fn node_toml_takes_a_name_or_falls_back_to_the_host() {
        let named = parse::<NodeFile>(Path::new("node.toml"), b"name = \"tower\"\n").unwrap();
        assert_eq!(named.name_or_host().as_str(), "tower");
        assert!(!named.svc.sudo);
        let error = parse::<NodeFile>(Path::new("node.toml"), b"name = \"Tower\"\n").unwrap_err();
        assert!(error.message.contains("line 1"), "{}", error.message);
        let empty = parse::<NodeFile>(Path::new("node.toml"), b"").unwrap();
        assert_eq!(empty.name_or_host(), NodeName::from_host());
        assert!(!empty.svc.sudo);
    }

    #[test]
    fn node_toml_parses_svc_sudo_strictly() {
        let enabled = parse::<NodeFile>(Path::new("node.toml"), b"[svc]\nsudo = true\n").unwrap();
        assert!(enabled.svc.sudo);
        let disabled = parse::<NodeFile>(Path::new("node.toml"), b"[svc]\n").unwrap();
        assert!(!disabled.svc.sudo);
        let wrong_type =
            parse::<NodeFile>(Path::new("node.toml"), b"[svc]\nsudo = \"yes\"\n").unwrap_err();
        assert!(
            wrong_type.message.contains("line 2"),
            "{}",
            wrong_type.message
        );
        let unknown =
            parse::<NodeFile>(Path::new("node.toml"), b"[svc]\nroot = true\n").unwrap_err();
        assert!(unknown.message.contains("line 2"), "{}", unknown.message);
        assert!(unknown.message.contains("root"), "{}", unknown.message);
    }

    fn node(text: &str) -> Result<NodeFile, ErrorBody> {
        parse::<NodeFile>(Path::new("node.toml"), text.as_bytes())
    }

    #[test]
    fn node_toml_reads_the_power_settings_it_documents() {
        let file = node(
            r#"
system = "linux"

[[busy.probes]]
name = "render"
run = ["pgrep", "-x", "blender"]

[[busy.probes]]
name = "backup"
run = ["backup-running"]
timeout_s = 20

[power]
sudo = true
sleep = ["systemctl", "hibernate"]
before_sleep = [["stop-keepawake"], ["sync"]]

[boot.windows]
efi_label = "Windows Boot Manager"

[boot.other]
arm = ["sudo", "-n", "grub-reboot", "Other"]
verify = ["check-next-entry", "Other"]
"#,
        )
        .unwrap();
        assert_eq!(file.system.as_ref().map(NodeName::as_str), Some("linux"));
        let Some(BusyConfig::Probes(probes)) = &file.busy else {
            panic!("{:?}", file.busy)
        };
        assert_eq!(probes[0].name, "render");
        assert_eq!(probes[0].timeout_s, DEFAULT_PROBE_S);
        assert_eq!(probes[1].timeout_s, 20);
        assert!(file.power.sudo);
        assert_eq!(
            file.power.sleep.as_deref(),
            Some(&["systemctl".to_owned(), "hibernate".to_owned()][..])
        );
        assert_eq!(file.power.before_sleep.len(), 2);
        assert_eq!(
            file.boot.get("windows"),
            Some(&BootTarget::EfiLabel("Windows Boot Manager".to_owned()))
        );
        assert!(matches!(
            file.boot.get("other"),
            Some(BootTarget::Commands { .. })
        ));

        let disarmed =
            node("[boot.rescue]\narm = [\"a\"]\nverify = [\"v\"]\ndisarm = [\"d\"]\n").unwrap();
        assert!(matches!(
            disarmed.boot.get("rescue"),
            Some(BootTarget::Commands { disarm: Some(argv), .. }) if argv == &["d".to_owned()]
        ));
        for wrong in [
            "[boot.windows]\nefi_label = \"Windows Boot Manager\"\ndisarm = [\"d\"]\n",
            "[boot.rescue]\narm = [\"a\"]\nverify = [\"v\"]\ndisarm = []\n",
        ] {
            assert!(node(wrong).is_err(), "{wrong}");
        }

        let never = node("busy = \"none\"\n").unwrap();
        assert_eq!(never.busy, Some(BusyConfig::Never));
        let unmonitored = node("").unwrap();
        assert_eq!(unmonitored.busy, None);
        assert!(unmonitored.boot.is_empty());
        assert!(!unmonitored.power.sudo);
        assert!(unmonitored.serve.ui);

        let no_ui = node("[serve]\nui = false\n").unwrap();
        assert!(!no_ui.serve.ui);
        let empty_serve = node("[serve]\n").unwrap();
        assert!(empty_serve.serve.ui);
    }

    #[test]
    fn node_toml_refuses_power_settings_that_would_mislead() {
        let cases: &[(&str, &str)] = &[
            ("busy = \"idle\"\n", "busy = \"none\""),
            ("busy = true\n", "busy"),
            ("[busy]\nprobes = []\n", "busy.probes is empty"),
            ("[busy]\nprobe = []\n", "probe"),
            (
                "[[busy.probes]]\nname = \"a\"\nrun = []\n",
                "busy.probes[0].run",
            ),
            (
                "[[busy.probes]]\nname = \"a\"\nrun = [\"x\"]\ntimeout_s = 0\n",
                "timeout_s",
            ),
            (
                "[[busy.probes]]\nname = \"a\"\nrun = [\"x\"]\ntimeout_s = 61\n",
                "timeout_s",
            ),
            (
                "[[busy.probes]]\nname = \"a\"\nrun = [\"x\"]\n[[busy.probes]]\nname = \"a\"\nrun = [\"y\"]\n",
                "already called",
            ),
            (
                "[[busy.probes]]\nname = \"a\"\nrun = [\"x\"]\ncommand = [\"y\"]\n",
                "command",
            ),
            ("[power]\nsleep = []\n", "power.sleep"),
            (
                "[power]\nbefore_sleep = [[\"\"]]\n",
                "power.before_sleep[0]",
            ),
            ("[power]\nsudo = \"yes\"\n", "line 2"),
            ("[boot.windows]\narm = [\"x\"]\n", "verify"),
            ("[boot.windows]\nverify = [\"x\"]\n", "arm"),
            (
                "[boot.windows]\nefi_label = \"W\"\narm = [\"x\"]\nverify = [\"y\"]\n",
                "not both",
            ),
            ("[boot.windows]\n", "efi_label"),
            ("[boot.windows]\nefi_label = \" \"\n", "empty"),
            ("[boot.Windows]\nefi_label = \"W\"\n", "boot.Windows"),
            ("[boot.windows]\nefi_lable = \"W\"\n", "efi_lable"),
            ("system = \"Linux\"\n", "line 1"),
        ];
        for (text, expected) in cases {
            let error = node(text).unwrap_err();
            assert_eq!(error.code, ErrorCode::Failed, "{text}");
            assert!(
                error.message.contains(expected),
                "{text:?}: {}",
                error.message
            );
        }
    }

    #[test]
    fn node_toml_parses_and_validates_devices_settings() {
        let parsed = node(
            "[devices]\nauthorized_keys = \"~/.ssh/custom_keys\"\nhost_keys = [\"/etc/ssh/ssh_host_ed25519_key.pub\"]\n",
        )
        .unwrap();
        assert_eq!(
            parsed.devices.authorized_keys.as_deref(),
            Some("~/.ssh/custom_keys")
        );
        assert_eq!(
            parsed.devices.host_keys,
            vec!["/etc/ssh/ssh_host_ed25519_key.pub"]
        );

        let win =
            node("[devices]\nauthorized_keys = 'C:\\Users\\me\\.ssh\\authorized_keys'\n").unwrap();
        assert_eq!(
            win.devices.authorized_keys.as_deref(),
            Some(r"C:\Users\me\.ssh\authorized_keys")
        );

        for bad in [
            "[devices]\nauthorized_keys = \"\"\n",
            "[devices]\nauthorized_keys = \"relative/authorized_keys\"\n",
            "[devices]\nauthorized_keys = \"/tmp/bad\\nline\"\n",
            "[devices]\nhost_keys = [\"relative.pub\"]\n",
            "[devices]\nunknown = true\n",
        ] {
            assert!(node(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn insert_node_name_preserves_existing_bytes_and_refuses_explicit_mismatch() {
        let studio = NodeName::try_from("studio".to_owned()).unwrap();
        let path = Path::new("node.toml");

        // Missing file creates minimal valid node.toml.
        let created = insert_node_name(None, path, &studio).unwrap();
        assert_eq!(
            created,
            InsertNodeName::Write(b"name = \"studio\"\n".to_vec())
        );

        // Existing file without name keeps every byte verbatim after the inserted line.
        let original =
            b"# Header comment\n# name = \"commented\"\nsystem = \"linux\"\n\n[svc]\nsudo = true # keep me";
        let updated = insert_node_name(Some(original), path, &studio).unwrap();
        let InsertNodeName::Write(written) = updated else {
            panic!("expected Write, got {updated:?}");
        };
        let expected_prefix = b"name = \"studio\"\n";
        assert!(written.starts_with(expected_prefix));
        assert_eq!(&written[expected_prefix.len()..], original);
        let parsed = parse::<NodeFile>(path, &written).unwrap();
        assert_eq!(parsed.name.as_ref(), Some(&studio));
        assert!(parsed.svc.sudo);

        // CRLF file uses CRLF for the inserted line and keeps CRLF body byte for byte.
        let crlf_original = b"[svc]\r\nsudo = true\r\n";
        let InsertNodeName::Write(crlf_written) =
            insert_node_name(Some(crlf_original), path, &studio).unwrap()
        else {
            panic!("expected Write for CRLF");
        };
        assert_eq!(
            crlf_written,
            b"name = \"studio\"\r\n[svc]\r\nsudo = true\r\n"
        );

        // UTF-8 BOM stays at byte 0 and the name line goes immediately after it.
        let bom_crlf = b"\xEF\xBB\xBF[svc]\r\nsudo = true\r\n";
        let InsertNodeName::Write(bom_written) =
            insert_node_name(Some(bom_crlf), path, &studio).unwrap()
        else {
            panic!("expected Write for BOM");
        };
        assert_eq!(
            bom_written,
            b"\xEF\xBB\xBFname = \"studio\"\r\n[svc]\r\nsudo = true\r\n"
        );
        let bom_parsed = parse::<NodeFile>(path, &bom_written).unwrap();
        assert_eq!(bom_parsed.name.as_ref(), Some(&studio));
        assert!(bom_parsed.svc.sudo);

        // Matching explicit name is a no-op.
        assert_eq!(
            insert_node_name(Some(b"name = \"studio\"\n"), path, &studio).unwrap(),
            InsertNodeName::AlreadyMatches
        );

        // Different explicit name is refused without modification.
        let mismatch = insert_node_name(Some(b"name = \"tower\"\n"), path, &studio).unwrap();
        assert_eq!(
            mismatch,
            InsertNodeName::ExplicitMismatch(NodeName::try_from("tower".to_owned()).unwrap())
        );

        // Unparseable node.toml returns an error rather than overwriting it.
        assert!(insert_node_name(Some(b"name = 3\n"), path, &studio).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn config_store_refuses_fifo_without_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("node.toml");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");

        let store = ConfigStore::new(dir.path());
        let started = Instant::now();
        let err = store.get::<NodeFile>().unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "reading a FIFO config file must fail without hanging, took {:?}",
            started.elapsed()
        );
        assert_eq!(err.code, ErrorCode::Failed);
        assert!(
            err.message.contains("not a regular file"),
            "unexpected error: {}",
            err.message
        );
    }
}

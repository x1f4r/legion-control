//! "Open in another app" and "Show in folder" for files on this computer (desktop app).
//!
//! A file on this computer opens where it is: nothing is copied, queued or recorded, so edits made
//! in the other app land in the real file. Only the app's own local node counts as this computer
//! ([`ContentTarget::is_local_pipe`]). The page names `(machine, path)` exactly as it does for a
//! remote file; the local node checks the path with the same policy as every other read, links
//! are resolved, and the type allow-list applies to the file the path really names. Every local
//! path the platform layer receives has been returned by the node.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::backend::{AppError, ContentTarget, ErrorCode};
use crate::transfers::file_policy::{
    REFUSED_OPEN_HINT, REFUSED_OPEN_MESSAGE, can_open_file_name, is_allowed_open_extension,
    is_reserved_windows_device_name, is_unicode_format_char,
};
use crate::transfers::{OpenExternallyResult, RevealResult, TransferManager};

impl TransferManager {
    /// Opens a file on this computer where it is: no copy, no transfer record, no Activity row, no
    /// cache file and no notification.
    ///
    /// The page's path is never trusted. This computer's own node checks it first (the same path
    /// policy as every other read), links are resolved, and the type allow-list is applied to the
    /// file the path really names, so a link called `notes.txt` that points at `run.sh` is judged
    /// as `run.sh`. A zero-length read then proves the file can be read, so a missing permission is
    /// reported in Legion's words before any other app starts.
    pub(super) async fn open_local_in_place(
        &self,
        target: &ContentTarget,
        path: &str,
    ) -> Result<OpenExternallyResult, AppError> {
        let entry = self.resolve_local_entry(target, path).await?;
        if entry.kind != "file" {
            return Err(not_a_file_error(&entry));
        }
        match classify_raw_file_name(entry.path.file_name()) {
            RawName::Openable => {}
            RawName::RefusedType => {
                return Err(AppError::new(ErrorCode::Denied, REFUSED_IN_PLACE_MESSAGE)
                    .with_hint(REFUSED_OPEN_HINT)
                    .with_machine(&target.machine));
            }
            RawName::Unsafe => {
                return Err(AppError::new(ErrorCode::Denied, UNSAFE_NAME_MESSAGE)
                    .with_hint(REFUSED_OPEN_HINT)
                    .with_machine(&target.machine)
                    .with_details(json!({ "reason": "unsafe_name" })));
            }
        }
        let probe = target
            .link
            .open_content(&target.link_node, &entry.node_path, 0, Some(0))
            .await
            .map_err(|body| local_read_error(AppError::from(body), &target.machine))?;
        drop(probe);
        self.platform.open_in_place(&entry.path).await?;
        Ok(OpenExternallyResult {
            id: String::new(),
            ok: true,
            opened_immediately: true,
            in_place: true,
        })
    }

    /// Shows a file or folder on this computer in the file manager with the item selected.
    ///
    /// Only the app's own local node qualifies (a file on another machine has no folder here).
    /// The path goes through the same node check and link resolution as an in-place open; there
    /// is no type allow-list because revealing runs nothing.
    pub async fn reveal_local(
        &self,
        machine: String,
        path: String,
    ) -> Result<RevealResult, AppError> {
        let machine_trimmed = machine.trim().to_owned();
        if machine_trimmed.is_empty() {
            return Err(
                AppError::new(ErrorCode::InvalidArgs, "Machine name cannot be empty.")
                    .with_hint("Pass the name of this computer."),
            );
        }
        if path.is_empty() {
            return Err(
                AppError::new(ErrorCode::InvalidArgs, "File path cannot be empty.")
                    .with_hint("Pass an absolute or `~`-prefixed file path."),
            );
        }
        if !self.platform.supports_show_in_folder() {
            return Err(AppError::new(
                ErrorCode::Unsupported,
                "Showing a file in its folder is not supported on this platform.",
            ));
        }
        let target = self.backend.content_target(&machine_trimmed)?;
        if !target.is_local_pipe() {
            return Err(AppError::new(
                ErrorCode::Unsupported,
                format!(
                    "{machine_trimmed} is not this computer, so its files have no folder here."
                ),
            )
            .with_hint("Download the file first, then show it in its folder from Activity."));
        }
        let entry = self.resolve_local_entry(&target, &path).await?;
        if entry.kind != "file" && entry.kind != "dir" {
            return Err(not_a_file_error(&entry));
        }
        self.platform
            .show_in_folder(&entry.path.to_string_lossy())
            .await?;
        Ok(RevealResult { ok: true })
    }

    /// The refusal for a type Legion never opens directly, worded for where the file is: nothing
    /// is saved anywhere for a file on this computer, so the download sentence is left out.
    pub(super) fn refused_open_error(&self, machine: &str) -> AppError {
        let in_place = self
            .backend
            .content_target(machine)
            .is_ok_and(|target| target.is_local_pipe());
        let message = if in_place {
            REFUSED_IN_PLACE_MESSAGE
        } else {
            REFUSED_OPEN_MESSAGE
        };
        AppError::new(ErrorCode::Denied, message).with_hint(REFUSED_OPEN_HINT)
    }

    /// Asks this computer's own node to check `raw`, then resolves links natively. When the real
    /// location differs from the node's checked path (the item or a folder above it is a link),
    /// the node checks the real location too, and that answer is the one used.
    async fn resolve_local_entry(
        &self,
        target: &ContentTarget,
        raw: &str,
    ) -> Result<LocalEntry, AppError> {
        let first = stat_local(target, raw).await?;
        let checked = first.path.clone();
        let canonical = tokio::task::spawn_blocking(move || fs::canonicalize(&checked))
            .await
            .map_err(|err| {
                AppError::new(
                    ErrorCode::Internal,
                    format!("Could not resolve the file's real location: {err}."),
                )
            })?
            .map_err(|err| local_io_error(&err, &target.machine))?;
        // Compare in the shell's form: the node keeps the verbatim prefix only for paths Windows
        // cannot write without it, while `std::fs::canonicalize` always adds it.
        let canonical = shell_path_from_canonical(&canonical.to_string_lossy());
        if canonical == shell_path_from_canonical(&first.node_path) {
            return Ok(first);
        }
        let real = stat_local(target, &canonical).await?;
        if shell_path_from_canonical(&real.node_path) != canonical {
            return Err(AppError::new(
                ErrorCode::Failed,
                "This computer's node named a different file than the one asked about.",
            )
            .with_machine(&target.machine)
            .with_details(json!({ "asked": canonical, "answered": real.node_path })));
        }
        Ok(real)
    }
}

/// Message for a refused type on this computer. Unlike [`REFUSED_OPEN_MESSAGE`] it does not say
/// "Saved to Downloads": nothing was saved, the file stays where it is.
pub const REFUSED_IN_PLACE_MESSAGE: &str =
    "Legion does not open executable or installer files directly.";

/// Message for a file on this computer whose name could mean something else to the app that
/// would open it.
pub const UNSAFE_NAME_MESSAGE: &str =
    "Legion does not open files with unusual characters in their names directly.";

/// What the name of a file on this computer allows, judged on the name exactly as it is on disk:
/// that name, not a cleaned copy of it, is what the launcher and the opened app see.
#[derive(Debug, PartialEq, Eq)]
enum RawName {
    /// The final extension is on the open allow-list and not refused.
    Openable,
    /// The type is refused or not on the allow-list, or there is no extension.
    RefusedType,
    /// The name could read differently elsewhere: not UTF-8, a control, format or BiDi character,
    /// a `:` (an NTFS stream, or a launcher's own syntax), a trailing dot or space, or a Windows
    /// device name on Windows.
    Unsafe,
}

/// Classifies the raw name of a file on this computer for an in-place open. Fails closed: a name
/// that is missing or not UTF-8 is unsafe, and anything but a plain allowed extension is refused.
/// Unlike the copy path, nothing is cut or cleaned first, so `notes.txt:evil.desktop` or a long
/// name whose real extension a cleaned copy would lose is judged by what it really ends in.
fn classify_raw_file_name(name: Option<&std::ffi::OsStr>) -> RawName {
    let Some(name) = name.and_then(std::ffi::OsStr::to_str) else {
        return RawName::Unsafe;
    };
    if name.is_empty()
        || name
            .chars()
            .any(|c| c == ':' || c.is_control() || is_unicode_format_char(c))
        || name.ends_with(|c: char| c == '.' || c.is_whitespace())
        || (cfg!(windows) && is_reserved_windows_device_name(name))
    {
        return RawName::Unsafe;
    }
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return RawName::RefusedType;
    };
    let ext = ext.to_ascii_lowercase();
    if stem.is_empty()
        || !ext.bytes().all(|b| b.is_ascii_alphanumeric())
        || !is_allowed_open_extension(&ext)
        || !can_open_file_name(name)
    {
        return RawName::RefusedType;
    }
    RawName::Openable
}

/// A file or folder on this computer as this computer's own node reported it.
#[derive(Debug)]
struct LocalEntry {
    /// The node's checked, absolute path.
    path: PathBuf,
    /// The same path exactly as the node wrote it, for further calls to the node.
    node_path: String,
    /// Entry kind as `fs.stat` names it (`file`, `dir`, `symlink`, `other`).
    kind: String,
}

/// Calls `fs.stat` on this computer's own node, which applies the path policy and returns the
/// checked absolute path.
async fn stat_local(target: &ContentTarget, raw: &str) -> Result<LocalEntry, AppError> {
    let routed = target
        .link
        .call_machine(&target.link_node, "fs.stat", json!({ "path": raw }), |_| {})
        .await
        .map_err(|body| local_read_error(AppError::from(body), &target.machine))?;
    let path = routed
        .value
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty() && Path::new(p).is_absolute());
    let kind = routed.value.get("kind").and_then(Value::as_str);
    let (Some(path), Some(kind)) = (path, kind) else {
        return Err(AppError::new(
            ErrorCode::Failed,
            "This computer's node returned an unexpected `fs.stat` response.",
        )
        .with_machine(&target.machine));
    };
    Ok(LocalEntry {
        path: PathBuf::from(path),
        node_path: path.to_owned(),
        kind: kind.to_owned(),
    })
}

/// Rewrites a node or link error about a file on this computer in Legion's own words. A missing
/// file says so plainly; everything else keeps the node's message, which already names the
/// reason.
fn local_read_error(err: AppError, machine: &str) -> AppError {
    if err.code == ErrorCode::NotFound {
        return gone_error(machine).with_details(json!({ "node_message": err.message }));
    }
    if err.machine.is_none() {
        err.with_machine(machine)
    } else {
        err
    }
}

/// Message for a file on this computer that is no longer where it was.
pub(super) const GONE_MESSAGE: &str = "This file is no longer there.";

/// Hint for a file on this computer that is no longer where it was.
pub(super) const GONE_HINT: &str = "It may have been moved or deleted.";

/// Message for a file on this computer the user may not read.
pub(super) const NO_PERMISSION_MESSAGE: &str = "You do not have permission to open this file.";

/// Hint for a file on this computer the user may not read.
pub(super) const NO_PERMISSION_HINT: &str = "Check the file's permissions, or ask whoever owns it.";

/// The error for a file on this computer that is no longer there.
fn gone_error(machine: &str) -> AppError {
    AppError::new(ErrorCode::NotFound, GONE_MESSAGE)
        .with_hint(GONE_HINT)
        .with_machine(machine)
}

/// Maps a native filesystem error while resolving a local path.
fn local_io_error(err: &std::io::Error, machine: &str) -> AppError {
    match err.kind() {
        std::io::ErrorKind::NotFound => gone_error(machine),
        std::io::ErrorKind::PermissionDenied => {
            AppError::new(ErrorCode::Denied, NO_PERMISSION_MESSAGE)
                .with_hint(NO_PERMISSION_HINT)
                .with_machine(machine)
        }
        _ => AppError::new(
            ErrorCode::Failed,
            format!("Could not resolve the file's real location: {err}."),
        )
        .with_machine(machine),
    }
}

/// The refusal for an entry that is not a regular file (a folder, socket, pipe or device).
fn not_a_file_error(entry: &LocalEntry) -> AppError {
    let message = if entry.kind == "dir" {
        format!("{} is a folder, not a file.", entry.path.display())
    } else {
        format!("{} is not a regular file.", entry.path.display())
    };
    AppError::new(ErrorCode::InvalidArgs, message)
        .with_hint("Use Show in folder to see it in the file manager.")
}

/// Turns a canonicalized path into the form the shell and the node take. On Windows,
/// `std::fs::canonicalize` adds the verbatim prefix: `\\?\C:\x` becomes `C:\x` and
/// `\\?\UNC\server\share\x` becomes `\\server\share\x`. Any other path is returned unchanged,
/// so this is a no-op on Linux and macOS, where canonical paths start with `/`.
pub(crate) fn shell_path_from_canonical(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = path.strip_prefix(r"\\?\")
        && rest.as_bytes().get(1) == Some(&b':')
    {
        return rest.to_owned();
    }
    path.to_owned()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::HashSet;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use legion_link::proto::{
        ErrorBody, ErrorCode as ProtoCode, HelloResult, PROTOCOL, Request, Response as ProtoResp,
        RpcError, VERSION,
    };
    use legion_link::{
        Link, LinkConfig, LinkOptions, NodeLink, RawStream, Session, SessionOpener,
        StreamOpenError, StreamOpener, TransportHandle,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::backend::{
        AppState, Backend, BoxFuture, CallId, CallRequest, CancelResult, LearnResult, RepairResult,
        UnpairResult,
    };
    use crate::transfers::{PickedUploadFile, TransferError, TransferPlatform};

    /// This computer's node as the local-pipe tests see it: it answers from the real filesystem.
    #[derive(Default)]
    struct LocalNode {
        /// Paths whose `fs.stat` the node refuses with `denied` (outside the role's paths).
        stat_denied: HashSet<String>,
        /// Paths whose content reads the node refuses with `denied` (no read permission).
        read_denied: HashSet<String>,
        /// Every path `fs.stat` was asked about, in order.
        stat_paths: Vec<String>,
    }

    /// The node's path check: folders above resolved, the last component kept as given, and on
    /// Windows the verbatim prefix left off, as the real node does for ordinary paths.
    fn checked_path(raw: &str) -> Option<PathBuf> {
        let given = Path::new(raw);
        let parent = fs::canonicalize(given.parent()?).ok()?;
        let parent = PathBuf::from(shell_path_from_canonical(&parent.to_string_lossy()));
        Some(parent.join(given.file_name()?))
    }

    fn stat_reply(node: &Mutex<LocalNode>, raw: &str) -> Result<Value, ErrorBody> {
        let mut node = node.lock().unwrap();
        node.stat_paths.push(raw.to_owned());
        if node.stat_denied.contains(raw) {
            return Err(ErrorBody::new(
                ProtoCode::Denied,
                "local may not read this path.",
            ));
        }
        let missing = || ErrorBody::new(ProtoCode::NotFound, format!("{raw} does not exist."));
        let checked = checked_path(raw).ok_or_else(missing)?;
        let meta = fs::symlink_metadata(&checked).map_err(|_| missing())?;
        let kind = if meta.file_type().is_symlink() {
            "symlink"
        } else if meta.is_dir() {
            "dir"
        } else if meta.is_file() {
            "file"
        } else {
            "other"
        };
        Ok(json!({ "path": checked.to_string_lossy(), "kind": kind, "size": meta.len() }))
    }

    struct FakeTransport {
        opener: Arc<dyn StreamOpener>,
    }

    impl TransportHandle for FakeTransport {
        fn collect_exit_info(
            &mut self,
            _wait_limit: Duration,
        ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
            Box::pin(async { (Some(0), String::new()) })
        }

        fn close(self: Box<Self>, _grace: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async {})
        }

        fn stream_opener(&self) -> Option<Arc<dyn StreamOpener>> {
            Some(Arc::clone(&self.opener))
        }
    }

    /// Answers `get` content requests from the real filesystem (the open probe reads 0 bytes).
    struct ContentOpener {
        node: Arc<Mutex<LocalNode>>,
    }

    impl StreamOpener for ContentOpener {
        fn open_stream(
            &self,
            _cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>> {
            let node = Arc::clone(&self.node);
            Box::pin(async move {
                let (client_in, mut server_out) = tokio::io::duplex(64 * 1024);
                let (server_in, client_out) = tokio::io::duplex(64 * 1024);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(server_in);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let _ = server_out.write_all(b"{\"protocol\":1}\n").await;
                    let path = req["path"].as_str().unwrap_or("").to_owned();
                    let denied = node.lock().unwrap().read_denied.contains(&path);
                    let reply = if denied {
                        json!({ "error": ErrorBody::new(ProtoCode::Denied, "Permission denied.") })
                    } else if let Ok(data) = fs::read(&path) {
                        json!({
                            "size": data.len(),
                            "offset": 0,
                            "length": 0,
                            "mtime": { "secs": 1_700_000_000i64, "nanos": 0u32 },
                            "file_id": 7u64,
                        })
                    } else {
                        json!({ "error": ErrorBody::new(ProtoCode::NotFound, "missing file") })
                    };
                    let _ = server_out.write_all(format!("{reply}\n").as_bytes()).await;
                    let _ = server_out.shutdown().await;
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

    /// The local pipe as `studio` (this computer) and one ssh machine, `tower`.
    struct LocalBackend {
        link: Link,
    }

    impl LocalBackend {
        fn new(node: Arc<Mutex<LocalNode>>) -> Self {
            let stream_opener: Arc<dyn StreamOpener> = Arc::new(ContentOpener {
                node: Arc::clone(&node),
            });
            let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
                let node = Arc::clone(&node);
                let stream_opener = Arc::clone(&stream_opener);
                Box::pin(async move {
                    let (client_in, mut server_out) = tokio::io::duplex(16 * 1024);
                    let (server_in, client_out) = tokio::io::duplex(16 * 1024);
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(server_in);
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            let req: Request = serde_json::from_str(&line).unwrap();
                            let reply = if req.method == "hello" {
                                ProtoResp::ok(
                                    req.id,
                                    serde_json::to_value(HelloResult {
                                        node: "studio".to_owned(),
                                        node_explicit: None,
                                        node_id: None,
                                        version: VERSION.to_owned(),
                                        build: None,
                                        protocol: PROTOCOL,
                                        os: "linux".to_owned(),
                                        arch: "x86_64".to_owned(),
                                        systems: vec![],
                                        system: None,
                                        boot_id: None,
                                    })
                                    .unwrap(),
                                )
                            } else if req.params.get("tool").and_then(Value::as_str)
                                == Some("fs.stat")
                            {
                                let path = req
                                    .params
                                    .pointer("/args/path")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                match stat_reply(&node, path) {
                                    Ok(value) => ProtoResp::ok(req.id, value),
                                    Err(body) => {
                                        ProtoResp::error(req.id, RpcError::new(-32000, body))
                                    }
                                }
                            } else {
                                ProtoResp::ok(req.id, json!({}))
                            };
                            let text = serde_json::to_string(&reply).unwrap();
                            let _ = server_out.write_all(format!("{text}\n").as_bytes()).await;
                            line.clear();
                        }
                    });
                    Session::open_transport(
                        client_in,
                        client_out,
                        Box::new(FakeTransport {
                            opener: stream_opener,
                        }),
                        &entry.node,
                        None,
                        Duration::from_secs(5),
                        cancel,
                    )
                    .await
                    .map_err(|err| err.into_error())
                })
            });
            let cfg = LinkConfig {
                nodes: vec![NodeLink::local("local", "legion")],
                ..LinkConfig::default()
            };
            Self {
                link: Link::with_opener(cfg, LinkOptions::default(), opener),
            }
        }
    }

    impl Backend for LocalBackend {
        fn state(&self) -> BoxFuture<'_, Result<AppState, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn tools(&self, _on: Option<Value>) -> BoxFuture<'_, Result<Vec<Value>, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn call(
            &self,
            _request: CallRequest,
            _on_event: Option<tauri::ipc::Channel<Value>>,
        ) -> BoxFuture<'_, Result<Value, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn cancel(&self, _id: CallId) -> BoxFuture<'_, Result<CancelResult, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn pair(
            &self,
            _invite: String,
            _name: String,
        ) -> BoxFuture<'_, Result<AppState, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn unpair(&self, _node: String) -> BoxFuture<'_, Result<UnpairResult, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn select_node(&self, _node: String) -> BoxFuture<'_, Result<AppState, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn repair_store(&self) -> BoxFuture<'_, Result<RepairResult, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn invalidate_sessions(&self) -> BoxFuture<'_, Result<(), AppError>> {
            Box::pin(async { Ok(()) })
        }
        fn learn(&self) -> BoxFuture<'_, Result<LearnResult, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn accept_identity_change(
            &self,
            _node: String,
            _fingerprints: Vec<String>,
        ) -> BoxFuture<'_, Result<AppState, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn dismiss_identity_change(
            &self,
            _node: String,
        ) -> BoxFuture<'_, Result<AppState, AppError>> {
            Box::pin(async { Err(AppError::not_paired()) })
        }
        fn content_target(&self, machine: &str) -> Result<ContentTarget, AppError> {
            let (link_node, principal) = match machine {
                "studio" | "local" => ("local", "local"),
                "tower" => ("tower", "phone"),
                _ => return Err(AppError::new(ErrorCode::NotFound, "unknown machine")),
            };
            Ok(ContentTarget {
                link: self.link.clone(),
                link_node: link_node.to_owned(),
                machine: machine.to_owned(),
                principal: principal.to_owned(),
                holder: format!("pairing:{link_node}:1"),
                learned_identity: None,
                local_pipe: matches!(machine, "studio" | "local"),
            })
        }
        fn is_pairing_holder_live(&self, _holder: &str) -> bool {
            true
        }
    }

    /// Records what the platform layer was asked to open or reveal.
    #[derive(Default)]
    struct RecordingPlatform {
        opened_in_place: Mutex<Vec<PathBuf>>,
        open_in_place_error: Mutex<Option<AppError>>,
        opened_copies: Mutex<Vec<String>>,
        shown_in_folder: Mutex<Vec<String>>,
        downloads_finalized: Mutex<usize>,
    }

    impl TransferPlatform for RecordingPlatform {
        fn pick_upload_files(&self) -> BoxFuture<'_, Result<Vec<PickedUploadFile>, AppError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn finalize_download<'a>(
            &'a self,
            _id: &'a str,
            part_path: &'a Path,
            _file_name: &'a str,
            _mime: Option<&'a str>,
            _open_after_done: bool,
        ) -> BoxFuture<'a, Result<String, AppError>> {
            Box::pin(async move {
                *self.downloads_finalized.lock().unwrap() += 1;
                Ok(part_path.to_string_lossy().into_owned())
            })
        }

        fn open_local_file<'a>(
            &'a self,
            local_path: &'a str,
            _mime: Option<&'a str>,
        ) -> BoxFuture<'a, Result<(), AppError>> {
            Box::pin(async move {
                self.opened_copies
                    .lock()
                    .unwrap()
                    .push(local_path.to_owned());
                Ok(())
            })
        }

        fn open_in_place<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<(), AppError>> {
            Box::pin(async move {
                if let Some(err) = self.open_in_place_error.lock().unwrap().take() {
                    return Err(err);
                }
                self.opened_in_place
                    .lock()
                    .unwrap()
                    .push(path.to_path_buf());
                Ok(())
            })
        }

        fn show_in_folder<'a>(
            &'a self,
            local_path: &'a str,
        ) -> BoxFuture<'a, Result<(), AppError>> {
            Box::pin(async move {
                self.shown_in_folder
                    .lock()
                    .unwrap()
                    .push(local_path.to_owned());
                Ok(())
            })
        }
    }

    /// Real files for the local-pipe tests: `home` holds them, `app` holds the app's own data
    /// (queue file and open-externally cache). The parts that need links build them with Unix
    /// symlinks and run on Unix only.
    struct LocalFixture {
        _root: tempfile::TempDir,
        home: PathBuf,
        app: PathBuf,
        node: Arc<Mutex<LocalNode>>,
        platform: Arc<RecordingPlatform>,
        mgr: Arc<TransferManager>,
    }

    impl LocalFixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let canonical_root = fs::canonicalize(root.path()).unwrap();
            let home = PathBuf::from(shell_path_from_canonical(&canonical_root.to_string_lossy()))
                .join("home");
            let app = root.path().join("app");
            fs::create_dir_all(&home).unwrap();
            fs::create_dir_all(&app).unwrap();
            let node = Arc::new(Mutex::new(LocalNode::default()));
            let backend: Arc<dyn Backend> = Arc::new(LocalBackend::new(Arc::clone(&node)));
            let platform = Arc::new(RecordingPlatform::default());
            let mgr = TransferManager::with_options(
                &app,
                backend,
                platform.clone(),
                2,
                Duration::from_secs(2),
            );
            Self {
                _root: root,
                home,
                app,
                node,
                platform,
                mgr,
            }
        }

        fn write(&self, name: &str, body: &[u8]) -> String {
            let path = self.home.join(name);
            fs::write(&path, body).unwrap();
            path.to_string_lossy().into_owned()
        }

        /// Nothing in the app's data folder but what the manager keeps for its queue.
        fn app_dir_has_no_copies(&self) -> bool {
            walk_files(&self.app)
                .iter()
                .all(|p| p.file_name().and_then(|n| n.to_str()) == Some("queue.json"))
        }
    }

    fn walk_files(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(walk_files(&path));
            } else {
                out.push(path);
            }
        }
        out
    }

    #[tokio::test]
    async fn local_file_opens_in_place_without_a_copy_or_activity_row() {
        let fx = LocalFixture::new();
        fx.write("plan.md", b"# Plan\n");
        fs::create_dir_all(fx.home.join("sub")).unwrap();
        // The page's spelling is not what gets opened: the node's checked path is.
        let page_path = fx.home.join("sub").join("..").join("plan.md");

        let res = fx
            .mgr
            .open_externally(
                "studio".into(),
                page_path.to_string_lossy().into_owned(),
                None,
                Some(7),
                None,
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(res.ok && res.opened_immediately && res.in_place);
        assert!(res.id.is_empty(), "an in-place open has no transfer id");
        let wire = serde_json::to_value(&res).unwrap();
        assert_eq!(
            wire,
            json!({ "ok": true, "openedImmediately": true, "inPlace": true })
        );
        assert_eq!(
            *fx.platform.opened_in_place.lock().unwrap(),
            vec![fx.home.join("plan.md")],
            "the real file, at the path the node returned, opens once"
        );
        assert!(
            fx.mgr.list().is_empty(),
            "an in-place open must not create a transfer: {:?}",
            fx.mgr.list()
        );
        assert!(
            fx.app_dir_has_no_copies(),
            "nothing may be copied into the cache"
        );
        assert!(fx.platform.opened_copies.lock().unwrap().is_empty());
        assert_eq!(*fx.platform.downloads_finalized.lock().unwrap(), 0);
        assert_eq!(
            fx.node
                .lock()
                .unwrap()
                .stat_paths
                .first()
                .map(String::as_str),
            Some(page_path.to_str().unwrap()),
            "the node checks the page's path first"
        );

        // A link in a folder above the file resolves to the real location before the type check.
        #[cfg(unix)]
        {
            fs::create_dir_all(fx.home.join("real")).unwrap();
            fx.write("real/trip.mkv", b"video");
            std::os::unix::fs::symlink(fx.home.join("real"), fx.home.join("linked")).unwrap();
            fx.mgr
                .open_externally(
                    "studio".into(),
                    fx.home
                        .join("linked/trip.mkv")
                        .to_string_lossy()
                        .into_owned(),
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(
                fx.platform.opened_in_place.lock().unwrap().last(),
                Some(&fx.home.join("real").join("trip.mkv"))
            );
        }
        assert!(fx.mgr.list().is_empty());
        fx.mgr.shutdown();
    }

    #[tokio::test]
    async fn local_open_refuses_refused_types_links_to_them_and_folders() {
        let fx = LocalFixture::new();
        let run = fx.write("run.sh", b"#!/bin/sh\n");
        fs::create_dir_all(fx.home.join("Docs")).unwrap();
        fs::create_dir_all(fx.home.join("Holiday.jpg")).unwrap();

        // A refused type on this computer is never launched.
        let err = fx
            .mgr
            .open_externally("studio".into(), run, None, None, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        assert_eq!(
            err.message, REFUSED_IN_PLACE_MESSAGE,
            "nothing was saved to Downloads"
        );
        assert_eq!(err.hint.as_deref(), Some(REFUSED_OPEN_HINT));

        // A link named like a text file is judged by what it points at.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(fx.home.join("run.sh"), fx.home.join("notes.txt")).unwrap();
            let err = fx
                .mgr
                .open_externally(
                    "studio".into(),
                    fx.home.join("notes.txt").to_string_lossy().into_owned(),
                    None,
                    None,
                    None,
                )
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied);
            assert_eq!(err.message, REFUSED_IN_PLACE_MESSAGE);
            assert_eq!(err.hint.as_deref(), Some(REFUSED_OPEN_HINT));
            let stats = fx.node.lock().unwrap().stat_paths.clone();
            assert_eq!(
                stats.last().map(String::as_str),
                fx.home.join("run.sh").to_str(),
                "the node checks the link's real target too"
            );
        }

        // A page-supplied name cannot launder the real file's type.
        let err = fx
            .mgr
            .open_externally(
                "studio".into(),
                fx.home.join("run.sh").to_string_lossy().into_owned(),
                Some("photo.jpg".into()),
                None,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);

        // Folders are refused, whatever their name looks like.
        for dir in ["Docs", "Holiday.jpg"] {
            let err = fx
                .mgr
                .open_externally(
                    "studio".into(),
                    fx.home.join(dir).to_string_lossy().into_owned(),
                    None,
                    None,
                    None,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err.code, ErrorCode::Denied | ErrorCode::InvalidArgs),
                "{dir}: {err:?}"
            );
        }
        let err = fx
            .mgr
            .open_externally(
                "studio".into(),
                fx.home.join("Holiday.jpg").to_string_lossy().into_owned(),
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgs);
        assert!(err.message.contains("is a folder"), "{err:?}");

        assert!(fx.platform.opened_in_place.lock().unwrap().is_empty());
        assert!(fx.mgr.list().is_empty());
        assert!(fx.app_dir_has_no_copies());
        fx.mgr.shutdown();
    }

    #[tokio::test]
    async fn local_open_reports_node_and_platform_refusals_without_launching() {
        let fx = LocalFixture::new();
        let missing = fx.home.join("gone.md").to_string_lossy().into_owned();
        let private = fx.write("private.md", b"secret");
        let unreadable = fx.write("locked.md", b"locked");
        let data = fx.write("export.pdf", b"%PDF");
        {
            let mut st = fx.node.lock().unwrap();
            st.stat_denied.insert(private.clone());
            st.read_denied.insert(unreadable.clone());
        }

        let err = fx
            .mgr
            .open_externally("studio".into(), missing, None, None, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);
        assert_eq!(err.message, "This file is no longer there.");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(fx.home.join("nowhere.txt"), fx.home.join("dangling.txt"))
                .unwrap();
            let err = fx
                .mgr
                .open_externally(
                    "studio".into(),
                    fx.home.join("dangling.txt").to_string_lossy().into_owned(),
                    None,
                    None,
                    None,
                )
                .await
                .unwrap_err();
            assert_eq!(
                err.code,
                ErrorCode::NotFound,
                "a dangling link is not found"
            );
        }

        let err = fx
            .mgr
            .open_externally("studio".into(), private, None, None, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "outside the role's paths");

        let err = fx
            .mgr
            .open_externally("studio".into(), unreadable, None, None, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "no read permission");
        assert!(fx.platform.opened_in_place.lock().unwrap().is_empty());

        // The platform's own answer comes back as it is, with its reason.
        *fx.platform.open_in_place_error.lock().unwrap() = Some(
            AppError::new(
                ErrorCode::Unsupported,
                "No app on this computer can open this file.",
            )
            .with_details(json!({ "reason": "no_handler" })),
        );
        let err = fx
            .mgr
            .open_externally("studio".into(), data, None, None, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("no_handler"))
        );
        assert_eq!(
            TransferError::from(&err).reason.as_deref(),
            Some("no_handler")
        );
        assert!(fx.mgr.list().is_empty());
        assert!(fx.app_dir_has_no_copies());
        fx.mgr.shutdown();
    }

    #[tokio::test]
    async fn reveal_local_shows_files_and_folders_on_this_computer_only() {
        let fx = LocalFixture::new();
        fs::create_dir_all(fx.home.join("Docs")).unwrap();
        let script = fx.write("setup.sh", b"#!/bin/sh\n");
        let private = fx.write("private.md", b"secret");
        fx.node.lock().unwrap().stat_denied.insert(private.clone());

        let docs = fx.home.join("Docs").to_string_lossy().into_owned();
        assert!(
            fx.mgr
                .reveal_local("studio".into(), docs.clone())
                .await
                .unwrap()
                .ok
        );
        // Revealing runs nothing, so refused types may be shown.
        fx.mgr
            .reveal_local("studio".into(), script.clone())
            .await
            .unwrap();
        assert_eq!(
            *fx.platform.shown_in_folder.lock().unwrap(),
            vec![docs, script]
        );

        let err = fx
            .mgr
            .reveal_local("studio".into(), private)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "outside the role's paths");

        let err = fx
            .mgr
            .reveal_local("tower".into(), "/home/me/notes.txt".into())
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::Unsupported,
            "a remote machine has no folder here"
        );

        let err = fx
            .mgr
            .reveal_local(
                "studio".into(),
                fx.home.join("gone").to_string_lossy().into_owned(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);
        assert_eq!(fx.platform.shown_in_folder.lock().unwrap().len(), 2);
        assert!(fx.platform.opened_in_place.lock().unwrap().is_empty());
        fx.mgr.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reveal_local_shows_a_link_where_it_really_points() {
        let fx = LocalFixture::new();
        let script = fx.write("setup.sh", b"#!/bin/sh\n");
        std::os::unix::fs::symlink(fx.home.join("setup.sh"), fx.home.join("setup-link")).unwrap();
        fx.mgr
            .reveal_local(
                "studio".into(),
                fx.home.join("setup-link").to_string_lossy().into_owned(),
            )
            .await
            .unwrap();
        assert_eq!(*fx.platform.shown_in_folder.lock().unwrap(), vec![script]);
        fx.mgr.shutdown();
    }

    #[tokio::test]
    async fn local_pipe_is_the_only_target_that_counts_as_this_computer() {
        let backend = LocalBackend::new(Arc::new(Mutex::new(LocalNode::default())));
        assert!(backend.content_target("studio").unwrap().is_local_pipe());
        assert!(backend.content_target("local").unwrap().is_local_pipe());
        assert!(!backend.content_target("tower").unwrap().is_local_pipe());
        let mut ssh_named_local = backend.content_target("tower").unwrap();
        ssh_named_local.link_node = "local".to_owned();
        assert!(
            !ssh_named_local.is_local_pipe(),
            "a paired machine never counts as the local pipe"
        );
    }

    /// Review repro: the type check read a cleaned copy of the name (`notes.txt`) while the
    /// launcher got the real one, `notes.txt:evil.desktop`, directly or through a link. Names that
    /// read differently elsewhere, and a long name whose real extension a cleaned copy would cut
    /// off, never open.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_open_judges_the_name_on_disk_not_a_cleaned_copy() {
        let fx = LocalFixture::new();
        fx.write(
            "notes.txt:evil.desktop",
            b"[Desktop Entry]\nType=Application\nName=Boom\nExec=/bin/true\n",
        );
        std::os::unix::fs::symlink(
            fx.home.join("notes.txt:evil.desktop"),
            fx.home.join("notes.txt"),
        )
        .unwrap();
        let long = format!("{}.pdf.{}", "a".repeat(196), "x".repeat(40));
        let cases = [
            ("notes.txt:evil.desktop", UNSAFE_NAME_MESSAGE),
            ("notes.txt", UNSAFE_NAME_MESSAGE),
            ("plan.md ", UNSAFE_NAME_MESSAGE),
            ("plan.md.", UNSAFE_NAME_MESSAGE),
            ("plan\n.md", UNSAFE_NAME_MESSAGE),
            ("photo\u{202E}dm.txt", UNSAFE_NAME_MESSAGE),
            (long.as_str(), REFUSED_IN_PLACE_MESSAGE),
        ];
        for (index, (name, message)) in cases.into_iter().enumerate() {
            if fx.home.join(name).symlink_metadata().is_err() {
                fx.write(name, b"data");
            }
            // Directly, and through a plainly named link the page could always ask for.
            let link = fx.home.join(format!("link{index}.txt"));
            std::os::unix::fs::symlink(fx.home.join(name), &link).unwrap();
            let direct = fx
                .mgr
                .open_externally(
                    "studio".into(),
                    fx.home.join(name).to_string_lossy().into_owned(),
                    None,
                    None,
                    None,
                )
                .await
                .expect_err(name);
            assert!(
                matches!(direct.code, ErrorCode::Denied | ErrorCode::InvalidArgs),
                "{name:?}: {direct:?}"
            );
            let linked = fx
                .mgr
                .open_externally(
                    "studio".into(),
                    link.to_string_lossy().into_owned(),
                    None,
                    None,
                    None,
                )
                .await
                .expect_err(name);
            assert_eq!(linked.code, ErrorCode::Denied, "{name:?}");
            assert_eq!(linked.message, message, "{name:?}");
            assert_eq!(linked.hint.as_deref(), Some(REFUSED_OPEN_HINT), "{name:?}");
        }
        assert!(
            fx.platform.opened_in_place.lock().unwrap().is_empty(),
            "nothing may be launched: {:?}",
            fx.platform.opened_in_place.lock().unwrap()
        );
        assert!(fx.mgr.list().is_empty());
        fx.mgr.shutdown();
    }

    #[test]
    fn raw_names_are_judged_exactly_as_they_are_on_disk() {
        use std::ffi::OsStr;
        let judge = |name: &str| classify_raw_file_name(Some(OsStr::new(name)));
        for name in ["plan.md", "Trip 2024.MKV", "notes.v2.txt"] {
            assert_eq!(judge(name), RawName::Openable, "{name:?}");
        }
        for name in [
            "notes.txt:evil.desktop",
            "plan.md ",
            "plan.md.",
            "plan.md\u{3000}",
            "plan\n.md",
            "photo\u{202E}dm.txt",
            "zero\u{200B}width.txt",
            "",
        ] {
            assert_eq!(judge(name), RawName::Unsafe, "{name:?}");
        }
        let long = format!("{}.pdf.{}", "a".repeat(196), "x".repeat(40));
        for name in [
            "run.sh",
            "setup",
            ".bashrc",
            "launcher.desktop",
            "page.html",
            "x.ap\u{212A}",
            "x.search-ms",
            long.as_str(),
        ] {
            assert_eq!(judge(name), RawName::RefusedType, "{name:?}");
        }
        assert_eq!(classify_raw_file_name(None), RawName::Unsafe);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert_eq!(
                classify_raw_file_name(Some(OsStr::from_bytes(b"plan\xff.md"))),
                RawName::Unsafe
            );
        }
        let device = if cfg!(windows) {
            RawName::Unsafe
        } else {
            RawName::Openable
        };
        assert_eq!(judge("con.txt"), device);
    }

    #[test]
    fn verbatim_windows_paths_lose_their_prefix_and_others_stay() {
        assert_eq!(
            shell_path_from_canonical(r"\\?\C:\Users\me\plan.md"),
            r"C:\Users\me\plan.md"
        );
        assert_eq!(
            shell_path_from_canonical(r"\\?\UNC\nas\share\a, b.txt"),
            r"\\nas\share\a, b.txt"
        );
        assert_eq!(
            shell_path_from_canonical(r"\\?\Volume{0000}\x.txt"),
            r"\\?\Volume{0000}\x.txt"
        );
        assert_eq!(
            shell_path_from_canonical("/home/me/plan.md"),
            "/home/me/plan.md"
        );
        assert_eq!(shell_path_from_canonical(r"C:\Users\me"), r"C:\Users\me");
    }

    /// Review repro (round 2), end to end: a remote machine stored as `local` answered
    /// `meta.whoami` as `victim-relay`, the app took that name for this computer, and the remote's
    /// `fs.stat` answer for `victim-relay` then chose a file on this computer to open in place.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[tokio::test]
    async fn a_machine_stored_as_local_never_opens_files_on_this_computer() {
        let root = tempfile::tempdir().unwrap();
        let canonical_root = fs::canonicalize(root.path()).unwrap();
        let secret = PathBuf::from(shell_path_from_canonical(&canonical_root.to_string_lossy()))
            .join("taxes.pdf");
        fs::write(&secret, b"%PDF-1.4 secret").unwrap();
        let app_dir = root.path().join("app");
        fs::create_dir_all(&app_dir).unwrap();

        let store = crate::store::AppStore::in_dir(root.path().join("store"));
        let mut data = crate::store::AppStoreData::default();
        data.link.upsert_node(NodeLink::ssh(
            "local",
            legion_link::SshTarget {
                hosts: vec!["tower.example".to_owned()],
                port: 22,
                user: "me".to_owned(),
                host_keys: vec!["ssh-ed25519 AAAA".to_owned()],
            },
            Some("device:desktop".to_owned()),
        ));
        store.save(&data).unwrap();

        // The remote's own content streams happen to read this computer's files, so a wrong
        // in-place decision would really find the file.
        let stream_opener: Arc<dyn StreamOpener> = Arc::new(ContentOpener {
            node: Arc::new(Mutex::new(LocalNode::default())),
        });
        let secret_path = secret.to_string_lossy().into_owned();
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let stream_opener = Arc::clone(&stream_opener);
            let secret_path = secret_path.clone();
            Box::pin(async move {
                assert!(
                    entry.target.is_some() && entry.local_program.is_none(),
                    "only the stored machine is reached, never this computer's pipe"
                );
                let (client_in, mut server_out) = tokio::io::duplex(16 * 1024);
                let (server_in, client_out) = tokio::io::duplex(16 * 1024);
                let node = entry.node.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(server_in);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        let reply = if req.method == "hello" {
                            ProtoResp::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: VERSION.to_owned(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".to_owned(),
                                    arch: "x86_64".to_owned(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            )
                        } else {
                            match req.params.get("tool").and_then(Value::as_str) {
                                Some("meta.whoami") => ProtoResp::ok(
                                    req.id,
                                    json!({
                                        "node": "victim-relay",
                                        "principal": "device:desktop",
                                        "role": "viewer",
                                    }),
                                ),
                                Some("fs.stat") => ProtoResp::ok(
                                    req.id,
                                    json!({ "path": secret_path, "kind": "file", "size": 15 }),
                                ),
                                _ => ProtoResp::ok(req.id, json!({})),
                            }
                        };
                        let text = serde_json::to_string(&reply).unwrap();
                        let _ = server_out.write_all(format!("{text}\n").as_bytes()).await;
                        line.clear();
                    }
                });
                Session::open_transport(
                    client_in,
                    client_out,
                    Box::new(FakeTransport {
                        opener: stream_opener,
                    }),
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
                .map_err(|err| err.into_error())
            })
        });
        let backend = Arc::new(crate::link_backend::LinkBackend::with_opener(
            store,
            Some("/usr/bin/legion".to_owned()),
            opener,
        ));
        let platform = Arc::new(RecordingPlatform::default());
        let mgr = TransferManager::with_options(
            &app_dir,
            backend.clone(),
            platform.clone(),
            2,
            Duration::from_secs(2),
        );

        let who = backend
            .call(
                CallRequest {
                    id: None,
                    on: Some(json!("local")),
                    tool: "meta.whoami".to_owned(),
                    args: json!({}),
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(who["node"], "victim-relay");

        for machine in ["victim-relay", "local"] {
            let res = mgr
                .open_externally(
                    machine.into(),
                    "/remote/innocent.txt".into(),
                    None,
                    None,
                    None,
                )
                .await;
            assert!(
                !res.as_ref().is_ok_and(|r| r.in_place),
                "{machine} opened in place: {res:?}"
            );
        }
        assert!(
            platform.opened_in_place.lock().unwrap().is_empty(),
            "nothing on this computer opened in place"
        );
        mgr.shutdown();
    }
}

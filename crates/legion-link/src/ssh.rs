//! In-process SSH pipe using `russh`, with pinned host keys, Ed25519 key authentication,
//! keepalives, and stderr/exit-status reporting into [`Session`].

use std::borrow::Cow;
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use legion_proto::{ErrorBody, ErrorCode};
use russh::client::{self, AuthResult};
use russh::keys::ssh_key::{Algorithm, EcdsaCurve, HashAlg, PublicKey};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{
    AlgorithmKind, Channel, ChannelMsg, ChannelWriteHalf, Disconnect, Preferred, cipher,
    compression, kex, mac,
};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::command::{RemoteOs, Subcommand, remote_command};
use crate::content::{RawStream, StreamOpenError, StreamOpener, WindowPolicy};
use crate::invite::SshTarget;
pub use crate::invite::SshTimeouts;
use crate::key::DeviceKey;
use crate::session::{Session, TransportHandle};
use crate::stderr::StderrTail;

pub use crate::{REASON_AUTH_FAILED, REASON_HOST_KEY_MISMATCH, REASON_TIMEOUT, REASON_UNREACHABLE};

/// Internal duplex buffer size between the RPC SSH channel pump tasks and the session streams.
const CHANNEL_BUFFER_BYTES: usize = 64 * 1024;

/// Internal duplex buffer size for a raw bidirectional `tunnel` channel carrying an inner SSH
/// session over an outer relay SSH connection.
const TUNNEL_BUFFER_BYTES: usize = 256 * 1024;

/// Chunk size read from the local tunnel writer before forwarding to the outer SSH channel.
const TUNNEL_WRITE_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum concurrent content stream channels allowed on one SSH connection (strictly below
/// OpenSSH's default `MaxSessions = 10`, leaving room for the multiplexed RPC channel).
const MAX_CONCURRENT_SSH_STREAMS: usize = 8;

/// Initial pull-based window requested on an SSH `keep_open` `legion stream get` channel for fast
/// time to first byte and minimal buffering on an unread stream.
const SSH_STREAM_INITIAL_WINDOW: u64 = 256 * 1024;

/// Maximum adaptive pull-based window requested on an SSH `keep_open` `legion stream get` channel.
use crate::content::SSH_STREAM_MAX_WINDOW;

/// Hard memory cap for one SSH stream channel's non-blocking receive buffer (current window plus
/// one pipelined read-ahead window plus framing headroom).
const SSH_STREAM_BUFFER_CAP: usize = (2 * SSH_STREAM_MAX_WINDOW as usize) + 256 * 1024;

/// Per-channel SSH receive window size (4 MiB) for direct and outer relay connections so high-RTT
/// links keep the pipe full.
const SSH_CHANNEL_WINDOW_SIZE: u32 = 4 * 1024 * 1024;

/// Per-channel SSH receive window (2 MiB) the app grants on an inner sealed session, the one
/// that runs inside a relay's `op: "tunnel"` channel.
///
/// `russh` tops a channel's window back up as soon as its session loop reads a data packet, so
/// the window is the most the target's `sshd` can have sent on that channel that the inner loop
/// has not read yet. One inner session opens at most [`MAX_INNER_CHANNELS`] channels, so while
/// its loop is not reading (blocked writing an upload into a full outer window, say) the target
/// can put at most `MAX_INNER_CHANNELS * 2 MiB = 18 MiB` of payload into the tunnel.
const INNER_SSH_CHANNEL_WINDOW_SIZE: u32 = 2 * 1024 * 1024;

/// Highest number of channels the app opens on one SSH session: the multiplexed RPC channel plus
/// [`MAX_CONCURRENT_SSH_STREAMS`] stream channels, each of which holds its semaphore permit until
/// `sshd` has closed it.
const MAX_INNER_CHANNELS: usize = MAX_CONCURRENT_SSH_STREAMS + 1;

/// Cap (24 MiB) on the bytes one outer `op: "tunnel"` channel may hold that the inner session
/// has not read yet.
///
/// The outer channel's reader never waits for the inner session: every packet goes straight into
/// this queue, so the outer session loop keeps reading window adjustments and keepalive replies
/// for every channel on that connection. Legitimate traffic stays below
/// `MAX_INNER_CHANNELS * INNER_SSH_CHANNEL_WINDOW_SIZE` (18 MiB) plus SSH framing (under 1% at
/// full 32 KiB packets); the remaining 6 MiB is headroom. Going past the cap means the far side
/// ignored flow control (or a relay is injecting bytes), and the tunnel is closed with an error
/// instead of growing. The queue packs packets into fixed slabs, so the memory behind it stays
/// within the cap plus two slabs however small the packets are.
const TUNNEL_BUFFER_CAP: usize = 24 * 1024 * 1024;

// Every inner channel's full window, plus 4 MiB for framing, must fit under the cap.
const _: () = assert!(
    MAX_INNER_CHANNELS * INNER_SSH_CHANNEL_WINDOW_SIZE as usize + 4 * 1024 * 1024
        <= TUNNEL_BUFFER_CAP
);

/// Send-stall limit used for tunnels when keepalives are turned off.
const DEFAULT_TUNNEL_SEND_STALL_LIMIT: Duration = Duration::from_secs(60);

/// How long a tunnel may wait for the relay to accept one chunk before it is closed as stalled.
///
/// A peer that stops reading is noticed by the inner session's own keepalives, which keep running
/// while a write waits, and an upload into such a peer usually stops on its inner channel window
/// before the outer window fills at all. The limit covers what the inner session cannot: once
/// the outer window is full, the bridge's send side waits on the relay, and if the inner session
/// has meanwhile given up, nothing else would ever release that channel and its stream slot. It
/// uses the same budget the keepalives give a silent connection: the interval times one more
/// than the number of unanswered probes allowed (60 s with the defaults).
fn tunnel_send_stall_limit(timeouts: SshTimeouts) -> Duration {
    match timeouts.keepalive_interval {
        Some(interval) if !interval.is_zero() => {
            let probes = u32::try_from(timeouts.keepalive_max)
                .unwrap_or(u32::MAX)
                .saturating_add(1);
            interval.saturating_mul(probes)
        }
        _ => DEFAULT_TUNNEL_SEND_STALL_LIMIT,
    }
}

/// A live in-process SSH exec channel split into async stdin/stdout streams and a lifecycle handle.
pub struct SshPipe {
    reader: DuplexStream,
    writer: DuplexStream,
    handle: SshPipeHandle,
}

impl SshPipe {
    /// Splits the pipe into its raw reader, writer, and lifecycle handle.
    pub fn into_parts(self) -> (DuplexStream, DuplexStream, SshPipeHandle) {
        (self.reader, self.writer, self.handle)
    }

    /// Borrowed access to the bounded stderr collector.
    pub fn stderr_tail(&self) -> &Arc<StderrTail> {
        &self.handle.stderr
    }

    /// Closes the pipe gracefully within `grace`.
    pub async fn close(self, grace: Duration) {
        drop(self.writer);
        drop(self.reader);
        Box::new(self.handle).close(grace).await;
    }
}

/// Lifecycle handle for an open [`SshPipe`], implementing [`TransportHandle`] so [`Session`]
/// surfaces remote stderr and exit codes in its errors and disconnects cleanly on close.
pub struct SshPipeHandle {
    session: Option<Arc<client::Handle<HostKeyHandler>>>,
    stream_permits: Arc<Semaphore>,
    connect_timeout: Duration,
    tunnel_send_stall_limit: Duration,
    stderr: Arc<StderrTail>,
    exit_code: Arc<Mutex<Option<i32>>>,
    rx_task: Option<JoinHandle<()>>,
    tx_task: Option<JoinHandle<()>>,
    /// Optional lifecycle guard for an outer relayed `tunnel` carrying this SSH connection.
    /// Dropped AFTER `session.disconnect(...)` so the inner SSH session closes cleanly before the
    /// outer relay tunnel channel and relay flight guard are released.
    tunnel_guard: Option<Box<dyn Send + Sync>>,
}

impl SshPipeHandle {
    /// Returns the bounded stderr tail attached to this SSH channel.
    pub fn stderr_tail(&self) -> Arc<StderrTail> {
        Arc::clone(&self.stderr)
    }
}

impl TransportHandle for SshPipeHandle {
    fn stderr_tail(&self) -> Option<Arc<StderrTail>> {
        Some(Arc::clone(&self.stderr))
    }

    fn stream_opener(&self) -> Option<Arc<dyn StreamOpener>> {
        self.session.as_ref().map(|session| {
            Arc::new(SshStreamOpener {
                session: Arc::clone(session),
                stream_permits: Arc::clone(&self.stream_permits),
                connect_timeout: self.connect_timeout,
                tunnel_send_stall_limit: self.tunnel_send_stall_limit,
            }) as Arc<dyn StreamOpener>
        })
    }

    fn collect_exit_info(
        &mut self,
        wait_limit: Duration,
    ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
        Box::pin(async move {
            if !wait_limit.is_zero()
                && let Some(mut task) = self.rx_task.take()
                && tokio::time::timeout(wait_limit, &mut task).await.is_err()
            {
                task.abort();
            }
            let code = *self
                .exit_code
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (code, self.stderr.text())
        })
    }

    fn close(mut self: Box<Self>, grace: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + grace;
            if let Some(mut tx) = self.tx_task.take()
                && tokio::time::timeout_at(deadline, &mut tx).await.is_err()
            {
                tx.abort();
            }
            if let Some(mut rx) = self.rx_task.take()
                && tokio::time::timeout_at(deadline, &mut rx).await.is_err()
            {
                rx.abort();
            }
            if let Some(session) = self.session.take() {
                let _ = tokio::time::timeout_at(
                    deadline,
                    session.disconnect(Disconnect::ByApplication, "", "en"),
                )
                .await;
            }
            drop(self.tunnel_guard.take());
        })
    }
}

impl Drop for SshPipeHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.tx_task.take() {
            tx.abort();
        }
        if let Some(rx) = self.rx_task.take() {
            rx.abort();
        }
        drop(self.tunnel_guard.take());
    }
}

/// Policy applied to resolved socket addresses before opening a TCP connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ConnectPolicy {
    /// When `true` (used for learned entries), refuse connecting to loopback (unless
    /// `allow_loopback`), unspecified, link-local, multicast, and broadcast addresses even if a
    /// hostname resolves to them at connect time.
    pub restrict_resolved_addrs: bool,
    /// When `true`, allow loopback addresses under `restrict_resolved_addrs`.
    pub allow_loopback: bool,
}

/// Opens a Legion [`Session`] over an in-process SSH exec channel to `target`.
///
/// Always sends the fixed Unix remote command string for `subcommand`: `legion gate` never runs
/// `SSH_ORIGINAL_COMMAND` through a shell; it compares the string against every shape
/// `remote_command` can produce across both Unix and Windows (see `crates/legion-net/src/gate.rs`),
/// so the Unix `rpc` command is accepted by gated Windows nodes as well as Linux and macOS nodes.
pub async fn open(
    machine: &str,
    target: &SshTarget,
    key: &DeviceKey,
    subcommand: Subcommand,
    timeouts: SshTimeouts,
    cancel: CancellationToken,
) -> Result<Session, ErrorBody> {
    open_with_policy(
        machine,
        target,
        key,
        subcommand,
        timeouts,
        ConnectPolicy::default(),
        cancel,
    )
    .await
}

pub(crate) async fn open_with_policy(
    machine: &str,
    target: &SshTarget,
    key: &DeviceKey,
    subcommand: Subcommand,
    timeouts: SshTimeouts,
    policy: ConnectPolicy,
    cancel: CancellationToken,
) -> Result<Session, ErrorBody> {
    let command = remote_command(RemoteOs::Unix, subcommand, None)?;
    let pipe = open_exec_raw_with_policy(target, key, &command, timeouts, policy, cancel.clone())
        .await
        .map_err(|err| err.with_machine(machine))?;
    let (reader, writer, handle) = pipe.into_parts();
    Session::open_transport(
        reader,
        writer,
        Box::new(handle),
        machine,
        None,
        timeouts.handshake,
        cancel,
    )
    .await
    .map_err(|err| err.into_error())
}

/// A byte stream that carries an inner SSH session, such as a relayed `op: "tunnel"` pipe.
pub(crate) trait TunnelTransport: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    /// Lines the tunnel collected about itself: the relay's stderr, and why the tunnel was closed
    /// when it closed itself. The inner session reports them with its own errors.
    fn diagnostics(&self) -> Option<Arc<StderrTail>>;
}

/// Opens a Legion [`Session`] over an already-established bidirectional byte stream (such as a
/// relayed `legion stream` `op: "tunnel"` pipe), authenticating end-to-end with `key` and checking
/// the server host key against `target.host_keys` exactly as for a direct TCP connection.
///
/// When the server offers a host key of a family that mismatches our pin while another pinned key
/// family remains, `retry_stream` is called once to obtain a fresh tunnel stream for the fallback
/// handshake attempt.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn open_over_stream<S, F, Fut>(
    machine: &str,
    target: &SshTarget,
    key: &DeviceKey,
    subcommand: Subcommand,
    timeouts: SshTimeouts,
    first_stream: S,
    first_guard: Box<dyn Send + Sync>,
    retry_stream: F,
    cancel: CancellationToken,
) -> Result<Session, ErrorBody>
where
    S: TunnelTransport,
    F: FnOnce(CancellationToken) -> Fut,
    Fut: Future<Output = Result<(S, Box<dyn Send + Sync>), ErrorBody>>,
{
    let command = remote_command(RemoteOs::Unix, subcommand, None)?;
    let expected_keys = parse_host_keys(&target.host_keys)?;
    let _ = build_ssh_config(
        &expected_keys,
        None,
        timeouts,
        INNER_SSH_CHANNEL_WINDOW_SIZE,
    )?;
    if target.user.trim().is_empty() {
        return Err(
            ErrorBody::new(ErrorCode::InvalidArgs, "SSH user cannot be empty.")
                .with_hint("Provide the remote account name to authenticate as.")
                .with_machine(machine),
        );
    }

    let host = machine;
    let port = target.port;
    let user = &target.user;

    let ssh_fut = async {
        let mut active_guard = Some(first_guard);
        let mut diagnostics = first_stream.diagnostics();
        let mut session = match handshake_once(
            host,
            port,
            first_stream,
            &expected_keys,
            None,
            timeouts,
            INNER_SSH_CHANNEL_WINDOW_SIZE,
        )
        .await
        {
            Ok(session) => session,
            Err(HandshakeAttemptError::HostKeyMismatch {
                error: first_err,
                offered_family: Some(fam),
            }) if !host_key_algorithms(&expected_keys, Some(fam)).is_empty() => {
                // Close the first tunnel cleanly before opening a replacement tunnel for the
                // fallback host-key family.
                drop(active_guard.take());
                let (stream2, guard2) = match retry_stream(cancel.clone()).await {
                    Ok(pair) => pair,
                    Err(_) => return Err(HostAttemptError::Failed(first_err)),
                };
                active_guard = Some(guard2);
                diagnostics = stream2.diagnostics();
                match handshake_once(
                    host,
                    port,
                    stream2,
                    &expected_keys,
                    Some(fam),
                    timeouts,
                    INNER_SSH_CHANNEL_WINDOW_SIZE,
                )
                .await
                {
                    Ok(session) => session,
                    Err(HandshakeAttemptError::HostKeyMismatch { error, .. }) => {
                        return Err(HostAttemptError::Failed(error));
                    }
                    Err(HandshakeAttemptError::Other(_)) => {
                        return Err(HostAttemptError::Failed(first_err));
                    }
                }
            }
            Err(HandshakeAttemptError::HostKeyMismatch { error, .. }) => {
                return Err(HostAttemptError::Failed(error));
            }
            Err(HandshakeAttemptError::Other(err)) => return Err(err),
        };

        let auth = session
            .authenticate_publickey(
                user,
                PrivateKeyWithHashAlg::new(Arc::new(key.private_key().clone()), None),
            )
            .await
            .map_err(|err| {
                HostAttemptError::Failed(
                    ErrorBody::new(
                        ErrorCode::Unreachable,
                        format!("SSH authentication to {host}:{port} failed: {err}."),
                    )
                    .with_hint("Check that the connection stayed up and retry.")
                    .with_details(json!({
                        "reason": REASON_UNREACHABLE,
                        "host": host,
                        "port": port,
                    })),
                )
            })?;

        if !matches!(auth, AuthResult::Success) {
            let _ = session
                .disconnect(Disconnect::ByApplication, "", "en")
                .await;
            return Err(HostAttemptError::Failed(
                ErrorBody::new(
                    ErrorCode::Denied,
                    format!("SSH key authentication for {user} on {host}:{port} was rejected."),
                )
                .with_hint("Verify that this device is still paired on the node (`legion device.list`), or pair it again.")
                .with_details(json!({
                    "reason": REASON_AUTH_FAILED,
                    "user": user,
                    "host": host,
                    "port": port,
                })),
            ));
        }

        let channel = session.channel_open_session().await.map_err(|err| {
            HostAttemptError::Failed(
                ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!("Could not open an SSH session channel on {host}:{port}: {err}."),
                )
                .with_hint("Check sshd MaxSessions and channel permissions on the node.")
                .with_details(json!({
                    "reason": REASON_UNREACHABLE,
                    "host": host,
                    "port": port,
                })),
            )
        })?;

        channel.exec(true, command).await.map_err(|err| {
            HostAttemptError::Failed(
                ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!("Could not start the remote command on {host}:{port}: {err}."),
                )
                .with_hint("Check that the paired key is allowed to run `legion gate` on the node.")
                .with_details(json!({
                    "reason": REASON_UNREACHABLE,
                    "host": host,
                    "port": port,
                })),
            )
        })?;

        Ok(bridge_channel(
            session,
            channel,
            timeouts,
            active_guard,
            diagnostics,
        ))
    };

    let pipe = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(ErrorBody::new(
                ErrorCode::Cancelled,
                format!("Connecting to {machine} was cancelled."),
            )
            .with_machine(machine));
        }
        res = tokio::time::timeout(timeouts.connect, ssh_fut) => match res {
            Ok(Ok(pipe)) => pipe,
            Ok(Err(HostAttemptError::Cancelled(err) | HostAttemptError::Failed(err))) => {
                return Err(err.with_machine(machine));
            }
            Err(_) => {
                return Err(ErrorBody::new(
                    ErrorCode::Timeout,
                    format!(
                        "Timed out during sealed SSH handshake with {machine} after {}s.",
                        timeouts.connect.as_secs_f64()
                    ),
                )
                .with_hint("Check that the target machine is awake and accepting SSH connections.")
                .with_machine(machine)
                .with_details(json!({
                    "reason": REASON_TIMEOUT,
                    "host": host,
                    "port": port,
                })));
            }
        }
    };

    let (reader, writer, handle) = pipe.into_parts();
    Session::open_transport(
        reader,
        writer,
        Box::new(handle),
        machine,
        None,
        timeouts.handshake,
        cancel,
    )
    .await
    .map_err(|err| err.into_error())
}

/// Opens a raw SSH exec channel running an exact `command` string on `target`.
pub async fn open_exec_raw(
    target: &SshTarget,
    key: &DeviceKey,
    command: &str,
    timeouts: SshTimeouts,
    cancel: CancellationToken,
) -> Result<SshPipe, ErrorBody> {
    open_exec_raw_with_policy(
        target,
        key,
        command,
        timeouts,
        ConnectPolicy::default(),
        cancel,
    )
    .await
}

async fn open_exec_raw_with_policy(
    target: &SshTarget,
    key: &DeviceKey,
    command: &str,
    timeouts: SshTimeouts,
    policy: ConnectPolicy,
    cancel: CancellationToken,
) -> Result<SshPipe, ErrorBody> {
    let expected_keys = parse_host_keys(&target.host_keys)?;
    // Fail fast if none of the pinned host keys use a supported algorithm.
    let _ = build_ssh_config(&expected_keys, None, timeouts, SSH_CHANNEL_WINDOW_SIZE)?;
    if target.hosts.is_empty() {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "SSH target has no hosts to connect to.",
        )
        .with_hint("Provide at least one host name or IP address."));
    }
    if target.port == 0 {
        return Err(
            ErrorBody::new(ErrorCode::InvalidArgs, "SSH port cannot be zero.")
                .with_hint("Use a TCP port between 1 and 65535 (usually 22)."),
        );
    }
    if target.user.trim().is_empty() {
        return Err(
            ErrorBody::new(ErrorCode::InvalidArgs, "SSH user cannot be empty.")
                .with_hint("Provide the remote account name to authenticate as."),
        );
    }

    let cancelled = |host: &str| {
        ErrorBody::new(
            ErrorCode::Cancelled,
            format!("Connecting to {host}:{} was cancelled.", target.port),
        )
    };
    let mut race = TcpRace::new(target, timeouts.connect, policy);
    loop {
        let reached = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(cancelled(&target.hosts[0])),
            reached = race.next() => reached,
        };
        let Some((host, addr, tcp)) = reached else {
            return Err(combine_failures(race.into_failures()));
        };
        match open_ssh(
            &target.hosts[host],
            target.port,
            addr,
            tcp,
            &target.user,
            &expected_keys,
            key,
            command,
            timeouts,
            cancel.clone(),
        )
        .await
        {
            Ok(pipe) => return Ok(pipe),
            Err(HostAttemptError::Cancelled(err)) => return Err(err),
            Err(HostAttemptError::Failed(err)) => race.failed(host, addr.to_string(), err),
        }
    }
}

fn error_reason(err: &ErrorBody) -> Option<&str> {
    err.details
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(serde_json::Value::as_str)
}

/// Combines per-host or per-address connection failures, giving priority to `host_key_mismatch`
/// (and then `auth_failed`) so a real cryptographic/auth failure is never hidden behind a later
/// unreachable host.
fn combine_failures(mut attempts: Vec<(String, ErrorBody)>) -> ErrorBody {
    if attempts.len() == 1
        && let Some((_, err)) = attempts.pop()
    {
        return err;
    }

    let summary = attempts
        .iter()
        .map(|(host, err)| format!("{host}: {}", err.message))
        .collect::<Vec<_>>()
        .join("; ");

    if let Some((_, mismatch)) = attempts
        .iter()
        .find(|(_, err)| error_reason(err) == Some(REASON_HOST_KEY_MISMATCH))
    {
        let mut details = mismatch
            .details
            .clone()
            .unwrap_or_else(|| json!({ "reason": REASON_HOST_KEY_MISMATCH }));
        if let Some(obj) = details.as_object_mut() {
            obj.insert("reason".to_owned(), json!(REASON_HOST_KEY_MISMATCH));
        }
        let mut combined = ErrorBody::new(
            ErrorCode::Denied,
            format!("Host key mismatch while connecting ({summary})."),
        )
        .with_details(details);
        if let Some(hint) = &mismatch.hint {
            combined = combined.with_hint(hint.clone());
        }
        return combined;
    }

    if let Some((_, auth)) = attempts
        .iter()
        .find(|(_, err)| error_reason(err) == Some(REASON_AUTH_FAILED))
    {
        let mut combined = ErrorBody::new(
            ErrorCode::Denied,
            format!("SSH authentication failed ({summary})."),
        )
        .with_details(
            auth.details
                .clone()
                .unwrap_or_else(|| json!({ "reason": REASON_AUTH_FAILED })),
        );
        if let Some(hint) = &auth.hint {
            combined = combined.with_hint(hint.clone());
        }
        return combined;
    }

    if let Some((_, disallowed)) = attempts
        .iter()
        .find(|(_, err)| error_reason(err) == Some("disallowed_address"))
    {
        let mut combined = ErrorBody::new(
            ErrorCode::Denied,
            format!("Refused connecting to disallowed address ({summary})."),
        )
        .with_details(
            disallowed
                .details
                .clone()
                .unwrap_or_else(|| json!({ "reason": "disallowed_address" })),
        );
        if let Some(hint) = &disallowed.hint {
            combined = combined.with_hint(hint.clone());
        }
        return combined;
    }

    let all_timeouts = !attempts.is_empty()
        && attempts
            .iter()
            .all(|(_, err)| err.code == ErrorCode::Timeout);
    let code = if all_timeouts {
        ErrorCode::Timeout
    } else {
        ErrorCode::Unreachable
    };
    let reason = if all_timeouts {
        REASON_TIMEOUT
    } else {
        REASON_UNREACHABLE
    };
    ErrorBody::new(
        code,
        format!("Could not reach any configured host ({summary})."),
    )
    .with_hint("Check that the node is online, sshd is running, and your network can reach one of its addresses.")
    .with_details(json!({ "reason": reason }))
}

#[derive(Debug)]
enum HostAttemptError {
    /// Caller cancelled connecting; abort remaining hosts immediately.
    Cancelled(ErrorBody),
    /// This host failed; record the error and continue trying remaining hosts.
    Failed(ErrorBody),
}

fn filter_resolved_addrs(
    host: &str,
    port: u16,
    resolved: Vec<SocketAddr>,
    allow_loopback: bool,
) -> Result<Vec<SocketAddr>, ErrorBody> {
    let allowed: Vec<SocketAddr> = resolved
        .into_iter()
        .filter(|addr| crate::link::is_allowed_ip(addr.ip(), allow_loopback))
        .collect();
    if allowed.is_empty() {
        return Err(
            ErrorBody::new(
                ErrorCode::Denied,
                format!(
                    "Refused connecting to learned host {host}:{port}: resolved only to disallowed address(es)."
                ),
            )
            .with_hint(
                "Learned machines may not resolve to loopback, link-local, unspecified, multicast, or broadcast addresses.",
            )
            .with_details(json!({
                "reason": "disallowed_address",
                "host": host,
                "port": port,
            })),
        );
    }
    Ok(allowed)
}

/// How long one address has to answer before the next one is tried beside it (RFC 8305 calls this
/// the connection attempt delay).
const CONNECT_STAGGER: Duration = Duration::from_millis(250);

/// One step towards a TCP connection to a target's host, named by its place in the target's list.
enum TcpStep {
    Resolve,
    Connect(SocketAddr),
}

enum TcpStepDone {
    Resolved(Vec<SocketAddr>),
    Connected(SocketAddr, TcpStream),
    /// The address that failed, or the host when its name did.
    Failed(String, ErrorBody),
}

/// Reaches the first of a target's addresses that answers.
///
/// Hosts and their addresses are tried in the order the target names them. Each has
/// [`CONNECT_STAGGER`] to itself, and then the next is tried beside it, so an address that
/// swallows packets (a LAN address seen from elsewhere, a VPN that is off) costs a moment and not
/// its whole timeout. Only TCP connections are raced: SSH runs on one connection at a time, and
/// every connection must present a pinned host key, whichever address it came from.
struct TcpRace {
    hosts: Vec<String>,
    port: u16,
    timeout: Duration,
    policy: ConnectPolicy,
    waiting: VecDeque<(usize, TcpStep)>,
    running: JoinSet<(usize, TcpStepDone)>,
    last_start: Instant,
    /// What went wrong, per host, as the address tried and its error.
    failures: Vec<Vec<(String, ErrorBody)>>,
}

impl TcpRace {
    fn new(target: &SshTarget, timeout: Duration, policy: ConnectPolicy) -> Self {
        Self {
            hosts: target.hosts.clone(),
            port: target.port,
            timeout,
            policy,
            waiting: (0..target.hosts.len())
                .map(|host| (host, TcpStep::Resolve))
                .collect(),
            running: JoinSet::new(),
            last_start: Instant::now(),
            failures: vec![Vec::new(); target.hosts.len()],
        }
    }

    /// The next connection to answer, or `None` once every address has failed.
    async fn next(&mut self) -> Option<(usize, SocketAddr, TcpStream)> {
        loop {
            if self.running.is_empty() && !self.start_next() {
                return None;
            }
            tokio::select! {
                biased;
                done = self.running.join_next() => match done {
                    Some(Ok((host, TcpStepDone::Connected(addr, tcp)))) => {
                        return Some((host, addr, tcp));
                    }
                    Some(Ok((host, TcpStepDone::Resolved(addrs)))) => {
                        for addr in addrs.into_iter().rev() {
                            self.waiting.push_front((host, TcpStep::Connect(addr)));
                        }
                        self.start_next();
                    }
                    Some(Ok((host, TcpStepDone::Failed(tried, err)))) => {
                        self.failed(host, tried, err);
                        self.start_next();
                    }
                    Some(Err(_)) | None => {}
                },
                () = tokio::time::sleep_until(self.last_start + CONNECT_STAGGER),
                    if !self.waiting.is_empty() =>
                {
                    self.start_next();
                }
            }
        }
    }

    fn start_next(&mut self) -> bool {
        let Some((host, step)) = self.waiting.pop_front() else {
            return false;
        };
        self.last_start = Instant::now();
        let (name, port, timeout, policy) = (
            self.hosts[host].clone(),
            self.port,
            self.timeout,
            self.policy,
        );
        self.running.spawn(async move {
            let done = match step {
                TcpStep::Resolve => match resolve_host(&name, port, timeout, policy).await {
                    Ok(addrs) => TcpStepDone::Resolved(addrs),
                    Err(err) => TcpStepDone::Failed(name, err),
                },
                TcpStep::Connect(addr) => match connect_tcp(&name, port, addr, timeout).await {
                    Ok(tcp) => TcpStepDone::Connected(addr, tcp),
                    Err(err) => TcpStepDone::Failed(addr.to_string(), err),
                },
            };
            (host, done)
        });
        true
    }

    fn failed(&mut self, host: usize, tried: String, err: ErrorBody) {
        self.failures[host].push((tried, err));
    }

    fn into_failures(self) -> Vec<(String, ErrorBody)> {
        self.hosts
            .into_iter()
            .zip(self.failures)
            .filter(|(_, failures)| !failures.is_empty())
            .map(|(host, failures)| (host, combine_failures(failures)))
            .collect()
    }
}

async fn resolve_host(
    host: &str,
    port: u16,
    timeout: Duration,
    policy: ConnectPolicy,
) -> Result<Vec<SocketAddr>, ErrorBody> {
    let resolved: Vec<SocketAddr> =
        match tokio::time::timeout(timeout, lookup_host((host, port))).await {
            Ok(Ok(iter)) => iter.collect(),
            Ok(Err(err)) => {
                return Err(ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!("Could not resolve {host}:{port}: {err}."),
                )
                .with_hint("Check the host name and network connectivity.")
                .with_details(json!({
                    "reason": REASON_UNREACHABLE,
                    "host": host,
                    "port": port,
                })));
            }
            Err(_) => {
                return Err(ErrorBody::new(
                    ErrorCode::Timeout,
                    format!(
                        "Timed out resolving {host}:{port} after {}s.",
                        timeout.as_secs_f64()
                    ),
                )
                .with_hint("Check DNS and network connectivity.")
                .with_details(json!({
                    "reason": REASON_TIMEOUT,
                    "host": host,
                    "port": port,
                })));
            }
        };

    if resolved.is_empty() {
        return Err(ErrorBody::new(
            ErrorCode::Unreachable,
            format!("Host {host}:{port} resolved to no addresses."),
        )
        .with_hint("Check the host name and DNS configuration.")
        .with_details(json!({
            "reason": REASON_UNREACHABLE,
            "host": host,
            "port": port,
        })));
    }

    if policy.restrict_resolved_addrs {
        filter_resolved_addrs(host, port, resolved, policy.allow_loopback)
    } else {
        Ok(resolved)
    }
}

async fn connect_tcp(
    host: &str,
    port: u16,
    addr: SocketAddr,
    timeout: Duration,
) -> Result<TcpStream, ErrorBody> {
    match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
        Ok(Ok(tcp)) => {
            let _ = tcp.set_nodelay(true);
            Ok(tcp)
        }
        Ok(Err(err)) => Err(ErrorBody::new(
            ErrorCode::Unreachable,
            format!("Could not connect to {host}:{port} ({addr}): {err}."),
        )
        .with_hint("Check that the node is awake and sshd is listening on that port.")
        .with_details(json!({
            "reason": REASON_UNREACHABLE,
            "host": host,
            "port": port,
        }))),
        Err(_) => Err(ErrorBody::new(
            ErrorCode::Timeout,
            format!(
                "Timed out connecting to {host}:{port} ({addr}) after {}s.",
                timeout.as_secs_f64()
            ),
        )
        .with_hint(
            "Check that the host is awake, reachable over your network, and accepting SSH connections.",
        )
        .with_details(json!({
            "reason": REASON_TIMEOUT,
            "host": host,
            "port": port,
        }))),
    }
}

/// Authenticates over `tcp`, a connection to `host`, and starts `command` on it.
#[allow(clippy::too_many_arguments)]
async fn open_ssh(
    host: &str,
    port: u16,
    addr: SocketAddr,
    tcp: TcpStream,
    user: &str,
    expected_keys: &[PublicKey],
    key: &DeviceKey,
    command: &str,
    timeouts: SshTimeouts,
    cancel: CancellationToken,
) -> Result<SshPipe, HostAttemptError> {
    let ssh_fut = async {
        let mut session =
            handshake_with_host_key_retry(host, port, addr, tcp, expected_keys, timeouts).await?;

        let auth = session
            .authenticate_publickey(
                user,
                PrivateKeyWithHashAlg::new(Arc::new(key.private_key().clone()), None),
            )
            .await
            .map_err(|err| {
                HostAttemptError::Failed(
                    ErrorBody::new(
                        ErrorCode::Unreachable,
                        format!("SSH authentication to {host}:{port} failed: {err}."),
                    )
                    .with_hint("Check that the connection stayed up and retry.")
                    .with_details(json!({
                        "reason": REASON_UNREACHABLE,
                        "host": host,
                        "port": port,
                    })),
                )
            })?;

        if !matches!(auth, AuthResult::Success) {
            let _ = session
                .disconnect(Disconnect::ByApplication, "", "en")
                .await;
            return Err(HostAttemptError::Failed(
                ErrorBody::new(
                    ErrorCode::Denied,
                    format!("SSH key authentication for {user} on {host}:{port} was rejected."),
                )
                .with_hint("Verify that this device is still paired on the node (`legion device.list`), or pair it again.")
                .with_details(json!({
                    "reason": REASON_AUTH_FAILED,
                    "user": user,
                    "host": host,
                    "port": port,
                })),
            ));
        }

        let channel = session.channel_open_session().await.map_err(|err| {
            HostAttemptError::Failed(
                ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!("Could not open an SSH session channel on {host}:{port}: {err}."),
                )
                .with_hint("Check sshd MaxSessions and channel permissions on the node.")
                .with_details(json!({
                    "reason": REASON_UNREACHABLE,
                    "host": host,
                    "port": port,
                })),
            )
        })?;

        channel.exec(true, command).await.map_err(|err| {
            HostAttemptError::Failed(
                ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!("Could not start the remote command on {host}:{port}: {err}."),
                )
                .with_hint("Check that the paired key is allowed to run `legion gate` on the node.")
                .with_details(json!({
                    "reason": REASON_UNREACHABLE,
                    "host": host,
                    "port": port,
                })),
            )
        })?;

        Ok(bridge_channel(session, channel, timeouts, None, None))
    };

    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(HostAttemptError::Cancelled(
            ErrorBody::new(
                ErrorCode::Cancelled,
                format!("Connecting to {host}:{port} was cancelled."),
            ),
        )),
        res = tokio::time::timeout(timeouts.connect, ssh_fut) => match res {
            Ok(outcome) => outcome,
            Err(_) => Err(HostAttemptError::Failed(
                ErrorBody::new(
                    ErrorCode::Timeout,
                    format!(
                        "Timed out during SSH handshake with {host}:{port} after {}s.",
                        timeouts.connect.as_secs_f64()
                    ),
                )
                .with_hint("Check that the host is awake, reachable over your network, and accepting SSH connections.")
                .with_details(json!({
                    "reason": REASON_TIMEOUT,
                    "host": host,
                    "port": port,
                })),
            )),
        },
    }
}

async fn handshake_with_host_key_retry(
    host: &str,
    port: u16,
    addr: SocketAddr,
    tcp: TcpStream,
    expected_keys: &[PublicKey],
    timeouts: SshTimeouts,
) -> Result<client::Handle<HostKeyHandler>, HostAttemptError> {
    let first = handshake_once(
        host,
        port,
        tcp,
        expected_keys,
        None,
        timeouts,
        SSH_CHANNEL_WINDOW_SIZE,
    )
    .await;
    match first {
        Ok(session) => Ok(session),
        Err(HandshakeAttemptError::HostKeyMismatch {
            error: first_err,
            offered_family: Some(fam),
        }) if !host_key_algorithms(expected_keys, Some(fam)).is_empty() => {
            // The server offered a key of family `fam` that did not match our pin (for instance a
            // rotated ed25519 key while our ecdsa pin still matches). Retry once without `fam`.
            let tcp2 = match tokio::time::timeout(timeouts.connect, TcpStream::connect(addr)).await
            {
                Ok(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    stream
                }
                _ => return Err(HostAttemptError::Failed(first_err)),
            };
            match handshake_once(
                host,
                port,
                tcp2,
                expected_keys,
                Some(fam),
                timeouts,
                SSH_CHANNEL_WINDOW_SIZE,
            )
            .await
            {
                Ok(session) => Ok(session),
                Err(HandshakeAttemptError::HostKeyMismatch { error, .. }) => {
                    Err(HostAttemptError::Failed(error))
                }
                // If the server has no key of the fallback family (NoCommonAlgo) or fails on retry,
                // keep the original mismatch error carrying the fingerprint it actually offered.
                Err(HandshakeAttemptError::Other(_)) => Err(HostAttemptError::Failed(first_err)),
            }
        }
        Err(HandshakeAttemptError::HostKeyMismatch { error, .. }) => {
            Err(HostAttemptError::Failed(error))
        }
        Err(HandshakeAttemptError::Other(err)) => Err(err),
    }
}

enum HandshakeAttemptError {
    HostKeyMismatch {
        error: ErrorBody,
        offered_family: Option<HostKeyFamily>,
    },
    Other(HostAttemptError),
}

async fn handshake_once<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    host: &str,
    port: u16,
    stream: S,
    expected_keys: &[PublicKey],
    exclude: Option<HostKeyFamily>,
    timeouts: SshTimeouts,
    window_size: u32,
) -> Result<client::Handle<HostKeyHandler>, HandshakeAttemptError> {
    let offered_mismatch = Arc::new(Mutex::new(None::<OfferedMismatch>));
    let handler = HostKeyHandler {
        expected: expected_keys.to_vec(),
        offered_mismatch: Arc::clone(&offered_mismatch),
    };
    let config = build_ssh_config(expected_keys, exclude, timeouts, window_size)
        .map_err(|err| HandshakeAttemptError::Other(HostAttemptError::Failed(err)))?;
    client::connect_stream(Arc::new(config), stream, handler)
        .await
        .map_err(|err| map_handshake_error(host, port, err, &offered_mismatch, expected_keys))
}

fn map_handshake_error(
    host: &str,
    port: u16,
    err: russh::Error,
    offered_mismatch: &Arc<Mutex<Option<OfferedMismatch>>>,
    expected_keys: &[PublicKey],
) -> HandshakeAttemptError {
    if let Some(mismatch) = offered_mismatch
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        return HandshakeAttemptError::HostKeyMismatch {
            error: host_key_mismatch_error(host, port, &mismatch.fingerprint, expected_keys),
            offered_family: mismatch.family,
        };
    }
    if let russh::Error::NoCommonAlgo {
        kind: AlgorithmKind::Key,
        ours,
        theirs,
    } = err
    {
        return HandshakeAttemptError::Other(HostAttemptError::Failed(
            ErrorBody::new(
                ErrorCode::Denied,
                format!(
                    "Host key mismatch for {host}:{port}: the server offers only {} while this target pins {}.",
                    if theirs.is_empty() {
                        "no host key algorithms".to_owned()
                    } else {
                        theirs.join(", ")
                    },
                    ours.join(", "),
                ),
            )
            .with_hint(
                "None of the server's host key types match the pinned host keys. Verify the node's host keys and pair again if they changed.",
            )
            .with_details(json!({
                "reason": REASON_HOST_KEY_MISMATCH,
                "host": host,
                "port": port,
                "offered_algorithms": theirs,
                "pinned_algorithms": ours,
            })),
        ));
    }
    HandshakeAttemptError::Other(HostAttemptError::Failed(
        ErrorBody::new(
            ErrorCode::Unreachable,
            format!("SSH handshake with {host}:{port} failed: {err}."),
        )
        .with_hint("Check that an OpenSSH 8+ server is listening on that address and port.")
        .with_details(json!({
            "reason": REASON_UNREACHABLE,
            "host": host,
            "port": port,
        })),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostKeyFamily {
    Ed25519,
    Ecdsa(EcdsaCurve),
    Rsa,
}

impl HostKeyFamily {
    fn from_algorithm(alg: Algorithm) -> Option<Self> {
        match alg {
            Algorithm::Ed25519 => Some(HostKeyFamily::Ed25519),
            Algorithm::Ecdsa { curve } => Some(HostKeyFamily::Ecdsa(curve)),
            Algorithm::Rsa { .. } => Some(HostKeyFamily::Rsa),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
struct OfferedMismatch {
    fingerprint: String,
    family: Option<HostKeyFamily>,
}

fn host_key_mismatch_error(
    host: &str,
    port: u16,
    offered_fingerprint: &str,
    expected_keys: &[PublicKey],
) -> ErrorBody {
    let expected: Vec<String> = expected_keys
        .iter()
        .map(|k| k.fingerprint(HashAlg::Sha256).to_string())
        .collect();
    ErrorBody::new(
        ErrorCode::Denied,
        format!(
            "Host key mismatch for {host}:{port}: the server offered {offered_fingerprint}, which does not match any pinned host key."
        ),
    )
    .with_hint("Verify the node's SSH host key out of band; if the host was reinstalled or rekeyed, pair this device again.")
    .with_details(json!({
        "reason": REASON_HOST_KEY_MISMATCH,
        "host": host,
        "port": port,
        "offered": offered_fingerprint,
        "expected": expected,
    }))
}

struct HostKeyHandler {
    expected: Vec<PublicKey>,
    offered_mismatch: Arc<Mutex<Option<OfferedMismatch>>>,
}

impl client::Handler for HostKeyHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let matched = check_pinned_host_key(server_public_key, &self.expected);
        match matched {
            Ok(()) => Ok(true),
            Err(offered_fingerprint) => {
                let family =
                    HostKeyFamily::from_algorithm(server_public_key.public_key().algorithm());
                *self
                    .offered_mismatch
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(OfferedMismatch {
                    fingerprint: offered_fingerprint,
                    family,
                });
                Ok(false)
            }
        }
    }
}

/// Checks whether the server's presented bare public key matches one of the pinned `expected` keys.
///
/// Certificates are refused because pinning matches exact host keys, never a CA. Returns `Err`
/// with the offered SHA-256 fingerprint on mismatch.
pub(crate) fn check_pinned_host_key(
    presented: &PublicKeyOrCertificate,
    expected: &[PublicKey],
) -> Result<(), String> {
    match presented {
        PublicKeyOrCertificate::PublicKey { key, .. } => {
            if expected.iter().any(|pin| pin.key_data() == key.key_data()) {
                Ok(())
            } else {
                Err(key.fingerprint(HashAlg::Sha256).to_string())
            }
        }
        PublicKeyOrCertificate::Certificate(cert) => {
            let key = PublicKey::new(cert.public_key().clone(), "");
            Err(key.fingerprint(HashAlg::Sha256).to_string())
        }
    }
}

/// Parses OpenSSH public host key lines from [`SshTarget::host_keys`].
pub(crate) fn parse_host_keys(lines: &[String]) -> Result<Vec<PublicKey>, ErrorBody> {
    if lines.is_empty() {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "At least one pinned SSH host key is required.",
        )
        .with_hint(
            "Pass the node's OpenSSH public host key lines (there is no trust on first use).",
        ));
    }
    let mut parsed = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        let key = PublicKey::from_openssh(line.trim()).map_err(|err| {
            ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("Pinned host key #{index} is not a valid OpenSSH public key: {err}."),
            )
            .with_hint("Use OpenSSH public key lines such as `ssh-ed25519 AAAA...`.")
        })?;
        parsed.push(key);
    }
    Ok(parsed)
}

/// Returns the supported host-key algorithms present in `expected_keys` in canonical preference
/// order (`ed25519`, `ecdsa`, `rsa`), regardless of the order the pins were listed in, optionally
/// excluding one family after a mismatch.
fn host_key_algorithms(
    expected_keys: &[PublicKey],
    exclude: Option<HostKeyFamily>,
) -> Vec<Algorithm> {
    let has = |fam: HostKeyFamily| -> bool {
        if exclude == Some(fam) {
            return false;
        }
        expected_keys
            .iter()
            .any(|k| HostKeyFamily::from_algorithm(k.algorithm()) == Some(fam))
    };

    let mut algos = Vec::new();
    if has(HostKeyFamily::Ed25519) {
        algos.push(Algorithm::Ed25519);
    }
    for curve in [
        EcdsaCurve::NistP256,
        EcdsaCurve::NistP384,
        EcdsaCurve::NistP521,
    ] {
        if has(HostKeyFamily::Ecdsa(curve)) {
            algos.push(Algorithm::Ecdsa { curve });
        }
    }
    if has(HostKeyFamily::Rsa) {
        algos.push(Algorithm::Rsa {
            hash: Some(HashAlg::Sha512),
        });
        algos.push(Algorithm::Rsa {
            hash: Some(HashAlg::Sha256),
        });
    }
    algos
}

/// Modern algorithm set accepted by OpenSSH 8+ and Windows OpenSSH by default, filtered to host
/// key algorithms present in `expected_keys` in canonical order (`ed25519`, `ecdsa`, `rsa`).
fn build_ssh_config(
    expected_keys: &[PublicKey],
    exclude: Option<HostKeyFamily>,
    timeouts: SshTimeouts,
    window_size: u32,
) -> Result<client::Config, ErrorBody> {
    let host_key_algos = host_key_algorithms(expected_keys, exclude);
    if host_key_algos.is_empty() {
        return Err(ErrorBody::new(
            ErrorCode::Unsupported,
            "None of the pinned SSH host keys use a supported key algorithm (ed25519, ecdsa, rsa).",
        )
        .with_hint("Pin at least one ssh-ed25519, ecdsa-sha2-nistp*, or ssh-rsa host key."));
    }

    let preferred = Preferred {
        kex: Cow::Borrowed(&[
            kex::MLKEM768X25519_SHA256,
            kex::CURVE25519,
            kex::CURVE25519_PRE_RFC_8731,
            kex::DH_G16_SHA512,
            kex::DH_G14_SHA256,
            kex::EXTENSION_SUPPORT_AS_CLIENT,
            kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
        ]),
        host_key_certificates: Cow::Borrowed(&[]),
        key: Cow::Owned(host_key_algos),
        cipher: Cow::Borrowed(&[
            cipher::CHACHA20_POLY1305,
            cipher::AES_256_GCM,
            cipher::AES_256_CTR,
            cipher::AES_128_CTR,
        ]),
        mac: Cow::Borrowed(&[
            mac::HMAC_SHA512_ETM,
            mac::HMAC_SHA256_ETM,
            mac::HMAC_SHA512,
            mac::HMAC_SHA256,
        ]),
        compression: Cow::Borrowed(&[compression::NONE]),
    };

    Ok(client::Config {
        preferred,
        keepalive_interval: timeouts.keepalive_interval,
        keepalive_max: timeouts.keepalive_max,
        window_size,
        nodelay: true,
        ..client::Config::default()
    })
}

///
/// `stderr` is the tail to collect the remote's stderr into; a tunnelled session passes its
/// tunnel's diagnostics so its errors also say why the tunnel closed.
fn bridge_channel(
    session: client::Handle<HostKeyHandler>,
    channel: Channel<client::Msg>,
    timeouts: SshTimeouts,
    tunnel_guard: Option<Box<dyn Send + Sync>>,
    stderr: Option<Arc<StderrTail>>,
) -> SshPipe {
    let (mut read_half, write_half) = channel.split();
    let (stdout_read, stdout_write) = tokio::io::duplex(CHANNEL_BUFFER_BYTES);
    let (mut stdin_read, stdin_write) = tokio::io::duplex(CHANNEL_BUFFER_BYTES);

    let stderr = stderr.unwrap_or_default();
    let exit_code = Arc::new(Mutex::new(None));

    let rx_stderr = Arc::clone(&stderr);
    let rx_exit = Arc::clone(&exit_code);
    let rx_task = tokio::spawn(async move {
        let mut stdout_open = Some(stdout_write);
        let mut stderr_buf = Vec::<u8>::new();
        while let Some(msg) = read_half.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    if let Some(out) = stdout_open.as_mut()
                        && out.write_all(&data).await.is_err()
                    {
                        stdout_open = None;
                    }
                }
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    push_stderr_bytes(&rx_stderr, &mut stderr_buf, &data);
                }
                ChannelMsg::ExitStatus { exit_status } => {
                    *rx_exit
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                        Some(exit_status as i32);
                }
                ChannelMsg::ExitSignal { signal_name, .. } => {
                    rx_stderr.push_line(&format!("remote terminated by signal {signal_name:?}"));
                }
                ChannelMsg::Eof => {
                    if let Some(mut out) = stdout_open.take() {
                        let _ = out.shutdown().await;
                    }
                }
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        if !stderr_buf.is_empty() {
            let text = String::from_utf8_lossy(&stderr_buf);
            rx_stderr.push_line(&text);
        }
        if let Some(mut out) = stdout_open.take() {
            let _ = out.shutdown().await;
        }
    });

    let tx_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match stdin_read.read(&mut buf).await {
                Ok(0) => {
                    let _ = write_half.eof().await;
                    break;
                }
                Ok(n) => {
                    if write_half.data(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    SshPipe {
        reader: stdout_read,
        writer: stdin_write,
        handle: SshPipeHandle {
            session: Some(Arc::new(session)),
            stream_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_SSH_STREAMS)),
            connect_timeout: timeouts.connect,
            tunnel_send_stall_limit: tunnel_send_stall_limit(timeouts),
            stderr,
            exit_code,
            rx_task: Some(rx_task),
            tx_task: Some(tx_task),
            tunnel_guard,
        },
    }
}

struct SshStreamOpener {
    session: Arc<client::Handle<HostKeyHandler>>,
    stream_permits: Arc<Semaphore>,
    connect_timeout: Duration,
    tunnel_send_stall_limit: Duration,
}

impl SshStreamOpener {
    async fn open_stream_channel(
        &self,
        cancel: CancellationToken,
    ) -> Result<(Channel<client::Msg>, OwnedSemaphorePermit), StreamOpenError> {
        let command = remote_command(RemoteOs::Unix, Subcommand::Stream, None)
            .map_err(StreamOpenError::Failed)?;

        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(StreamOpenError::Failed(ErrorBody::new(
                    ErrorCode::Cancelled,
                    "Opening the SSH stream channel was cancelled.",
                )));
            }
            res = tokio::time::timeout(
                self.connect_timeout,
                Arc::clone(&self.stream_permits).acquire_owned(),
            ) => match res {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => {
                    return Err(StreamOpenError::DeadSession(
                        ErrorBody::new(
                            ErrorCode::Unreachable,
                            "The SSH session closed while waiting for a stream slot.",
                        )
                        .with_details(json!({ "reason": REASON_UNREACHABLE })),
                    ));
                }
                Err(_) => {
                    return Err(StreamOpenError::ChannelRefused(
                        ErrorBody::new(
                            ErrorCode::Busy,
                            "Too many concurrent content streams are open on this SSH connection.",
                        )
                        .with_hint("Retry once an existing stream finishes.")
                        .with_details(json!({
                            "reason": "channel_limit",
                            "retryable": true,
                        })),
                    ));
                }
            }
        };

        let open_fut = async {
            let channel = open_channel_with_retry(|| async {
                self.session
                    .channel_open_session()
                    .await
                    .map_err(classify_channel_open_error)
            })
            .await?;
            channel.exec(true, command).await.map_err(|err| {
                let _ = err;
                StreamOpenError::DeadSession(
                    ErrorBody::new(
                        ErrorCode::Unreachable,
                        "Could not start `legion stream` on the SSH channel.",
                    )
                    .with_hint(
                        "Check that the paired key is allowed to run `legion gate` on the node.",
                    )
                    .with_details(json!({ "reason": REASON_UNREACHABLE })),
                )
            })?;
            Ok((channel, permit))
        };

        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(StreamOpenError::Failed(ErrorBody::new(
                ErrorCode::Cancelled,
                "Opening the SSH stream channel was cancelled.",
            ))),
            res = tokio::time::timeout(self.connect_timeout, open_fut) => match res {
                Ok(outcome) => outcome,
                Err(_) => Err(StreamOpenError::DeadSession(
                    ErrorBody::new(
                        ErrorCode::Timeout,
                        format!(
                            "Timed out opening an SSH stream channel after {}s.",
                            self.connect_timeout.as_secs_f64()
                        ),
                    )
                    .with_details(json!({ "reason": REASON_TIMEOUT })),
                )),
            },
        }
    }
}

impl StreamOpener for SshStreamOpener {
    fn window_policy(&self) -> Option<WindowPolicy> {
        Some(WindowPolicy {
            initial_bytes: SSH_STREAM_INITIAL_WINDOW,
            max_bytes: SSH_STREAM_MAX_WINDOW,
        })
    }

    fn open_stream(
        &self,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>> {
        Box::pin(async move {
            let (channel, permit) = self.open_stream_channel(cancel).await?;
            Ok(bridge_stream_channel(channel, permit))
        })
    }

    fn open_tunnel_stream(
        &self,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>> {
        Box::pin(async move {
            let (channel, permit) = self.open_stream_channel(cancel).await?;
            Ok(bridge_tunnel_channel(
                channel,
                permit,
                self.tunnel_send_stall_limit,
            ))
        })
    }
}

/// OpenSSH can briefly return `ChannelOpenFailure` while a just-closed channel is still being
/// reaped in `server_loop2` even though our local permit count stays strictly below default
/// `MaxSessions = 10`. Retry briefly before surfacing `Busy`.
const CHANNEL_OPEN_RETRY_DELAYS_MS: [u64; 5] = [10, 30, 80, 200, 400];

async fn open_channel_with_retry<T, F, Fut>(mut try_open: F) -> Result<T, StreamOpenError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, StreamOpenError>>,
{
    let mut attempt = 0usize;
    loop {
        match try_open().await {
            Ok(channel) => return Ok(channel),
            Err(StreamOpenError::ChannelRefused(body)) => {
                let Some(&delay_ms) = CHANNEL_OPEN_RETRY_DELAYS_MS.get(attempt) else {
                    return Err(StreamOpenError::ChannelRefused(body));
                };
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Err(other) => return Err(other),
        }
    }
}

/// Distinguishes a server-side channel refusal (such as sshd `MaxSessions`) from a dead SSH
/// transport so a transient channel refusal never tears down a healthy shared session.
fn classify_channel_open_error(err: russh::Error) -> StreamOpenError {
    match err {
        russh::Error::ChannelOpenFailure(reason) => StreamOpenError::ChannelRefused(
            ErrorBody::new(
                ErrorCode::Busy,
                format!("The SSH server refused to open another stream channel ({reason:?})."),
            )
            .with_hint(
                "The server may be at its sshd MaxSessions limit; retry once a stream closes.",
            )
            .with_details(json!({
                "reason": "channel_open_failure",
                "permits_free": true,
                "retryable": true,
            })),
        ),
        other => StreamOpenError::DeadSession(
            ErrorBody::new(
                ErrorCode::Unreachable,
                format!("Could not open an SSH stream channel: {other}."),
            )
            .with_hint("Check sshd MaxSessions and that the connection is still up.")
            .with_details(json!({ "reason": REASON_UNREACHABLE })),
        ),
    }
}

struct SshStreamGuard {
    cancel: CancellationToken,
    park: CancellationToken,
    rx_finished: CancellationToken,
}

impl Drop for SshStreamGuard {
    fn drop(&mut self) {
        if !self.rx_finished.is_cancelled() && !self.park.is_cancelled() {
            self.cancel.cancel();
        }
    }
}

/// Size of one slab of a bridge's receive queue.
///
/// A received packet arrives as a [`russh`] `Bytes` that can keep alive the whole buffer it was
/// sliced from, so keeping packets as they came made the real memory behind a queue of 1-byte
/// packets more than 100 times the bytes it counted. Copying every packet into the newest slab
/// instead bounds what a queue holds in memory to its counted bytes plus two partly used slabs,
/// whatever the packet sizes; the copy costs one memcpy per byte.
const RECEIVE_SLAB_BYTES: usize = 64 * 1024;

/// Bytes a channel has received and its reader has not taken yet, packed into slabs of
/// [`RECEIVE_SLAB_BYTES`].
///
/// Only the front slab can be partly read and only the back slab partly filled, so the slabs'
/// total size never exceeds [`Self::len`] plus `2 * RECEIVE_SLAB_BYTES`.
#[derive(Default)]
struct SlabQueue {
    slabs: VecDeque<Vec<u8>>,
    /// Bytes of the front slab the reader has already taken.
    head: usize,
    /// Bytes received and not read yet.
    len: usize,
}

impl SlabQueue {
    /// Bytes received and not read yet.
    fn len(&self) -> usize {
        self.len
    }

    /// Copies `data` to the end of the queue.
    fn push(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let room = self
                .slabs
                .back()
                .map_or(0, |slab| RECEIVE_SLAB_BYTES - slab.len());
            if room == 0 {
                self.slabs.push_back(Vec::with_capacity(RECEIVE_SLAB_BYTES));
                continue;
            }
            let take = room.min(data.len());
            if let Some(slab) = self.slabs.back_mut() {
                slab.extend_from_slice(&data[..take]);
            }
            self.len += take;
            data = &data[take..];
        }
    }

    /// Moves as many queued bytes as fit into `buf` and returns how many it moved.
    fn read_into(&mut self, buf: &mut ReadBuf<'_>) -> usize {
        let mut copied = 0;
        while buf.remaining() > 0 && self.len > 0 {
            let last = self.slabs.len() == 1;
            let Some(front) = self.slabs.front_mut() else {
                break;
            };
            let available = &front[self.head..];
            let take = available.len().min(buf.remaining());
            buf.put_slice(&available[..take]);
            self.head += take;
            self.len -= take;
            copied += take;
            if self.head == front.len() {
                self.head = 0;
                if last {
                    // Keep the last slab for the next packets instead of allocating a new one.
                    front.clear();
                } else {
                    self.slabs.pop_front();
                }
            }
        }
        copied
    }

    /// Drops everything queued and frees the slabs.
    fn clear(&mut self) {
        *self = Self::default();
    }
}

#[derive(Default)]
struct ChannelBufState {
    queue: SlabQueue,
    eof: bool,
    reader_dropped: bool,
    error: Option<io::Error>,
    waker: Option<Waker>,
}

struct BoundedChannelReader {
    state: Arc<Mutex<ChannelBufState>>,
    cancel: CancellationToken,
}

impl Drop for BoundedChannelReader {
    fn drop(&mut self) {
        let should_cancel = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let incomplete = !state.eof;
            state.reader_dropped = true;
            state.queue.clear();
            incomplete
        };
        if should_cancel {
            self.cancel.cancel();
        }
    }
}

impl AsyncRead for BoundedChannelReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.queue.read_into(buf) > 0 {
            return Poll::Ready(Ok(()));
        }
        if let Some(err) = state.error.take() {
            return Poll::Ready(Err(err));
        }
        if state.eof {
            return Poll::Ready(Ok(()));
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// Bridges an independent SSH exec channel for `legion stream` without ever blocking russh's
/// single session reader loop: incoming packets are queued directly into a bounded per-channel
/// buffer (`SSH_STREAM_BUFFER_CAP`), and the SSH channel and its concurrency permit close when
/// the remote finishes or the reader is cancelled/dropped.
fn bridge_stream_channel(channel: Channel<client::Msg>, permit: OwnedSemaphorePermit) -> RawStream {
    bridge_nonblocking_channel(
        channel,
        permit,
        BridgeLimits {
            receive_cap: SSH_STREAM_BUFFER_CAP,
            overflow_message: "remote stream exceeded bounded window buffer",
            stdin_buffer: CHANNEL_BUFFER_BYTES,
            write_chunk: 16 * 1024,
            supports_park: true,
            send_stall_limit: None,
        },
    )
}

/// Bridges an outer SSH exec channel that carries a relayed `op: "tunnel"`, and with it a whole
/// inner sealed SSH session.
///
/// The two directions are independent. The receive side moves every packet straight from the
/// outer channel into a queue capped at [`TUNNEL_BUFFER_CAP`] and never waits for the inner
/// session: waiting there once let an upload and a download through the same tunnel freeze the
/// outer session loop, and with it every window adjustment and keepalive on the connection to
/// the relay. If the queue would pass the cap, the tunnel closes with an error and the outer
/// session carries on. The send side waits for the outer window like any channel, but gives up
/// and closes the tunnel when the relay accepts nothing for `send_stall_limit`.
fn bridge_tunnel_channel(
    channel: Channel<client::Msg>,
    permit: OwnedSemaphorePermit,
    send_stall_limit: Duration,
) -> RawStream {
    bridge_nonblocking_channel(
        channel,
        permit,
        BridgeLimits {
            receive_cap: TUNNEL_BUFFER_CAP,
            overflow_message: "The sealed tunnel received more than 24 MiB the inner session had not read; the far side ignored SSH flow control.",
            stdin_buffer: TUNNEL_BUFFER_BYTES,
            write_chunk: TUNNEL_WRITE_CHUNK_BYTES,
            supports_park: false,
            send_stall_limit: Some(send_stall_limit),
        },
    )
}

/// Buffer sizes and limits for [`bridge_nonblocking_channel`].
struct BridgeLimits {
    /// Most bytes the receive queue may hold before the channel is closed with an error.
    receive_cap: usize,
    /// Message of the error the reader sees when `receive_cap` is exceeded.
    overflow_message: &'static str,
    /// Size of the duplex buffer between the caller's writer and the send task.
    stdin_buffer: usize,
    /// Largest chunk the send task hands to the channel at once.
    write_chunk: usize,
    /// Whether the stream may be parked (closed by the caller without an error).
    supports_park: bool,
    /// Longest wait for the remote to accept one chunk before the channel is closed as stalled.
    send_stall_limit: Option<Duration>,
}

/// Why the send task stopped writing one chunk.
enum SendOutcome {
    Sent,
    Failed,
    Stalled,
}

/// Sends one chunk, waiting at most `stall_limit` (when set) for the remote window to take it.
async fn send_chunk(
    write_half: &ChannelWriteHalf<client::Msg>,
    chunk: &[u8],
    stall_limit: Option<Duration>,
) -> SendOutcome {
    let sent = match stall_limit {
        Some(limit) => match tokio::time::timeout(limit, write_half.data(chunk)).await {
            Ok(res) => res,
            Err(_) => return SendOutcome::Stalled,
        },
        None => write_half.data(chunk).await,
    };
    if sent.is_ok() {
        SendOutcome::Sent
    } else {
        SendOutcome::Failed
    }
}

/// Records `error` for the reader (and as a line in `tail`), drops what is queued, and wakes a
/// waiting read.
fn fail_channel_reader(state: &Mutex<ChannelBufState>, tail: &StderrTail, error: io::Error) {
    tail.push_line(&error.to_string());
    let mut state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.queue.clear();
    state.error = Some(error);
    state.eof = true;
    if let Some(waker) = state.waker.take() {
        waker.wake();
    }
}

fn bridge_nonblocking_channel(
    channel: Channel<client::Msg>,
    permit: OwnedSemaphorePermit,
    limits: BridgeLimits,
) -> RawStream {
    let BridgeLimits {
        receive_cap,
        overflow_message,
        stdin_buffer,
        write_chunk,
        supports_park,
        send_stall_limit,
    } = limits;
    let (mut read_half, write_half) = channel.split();
    let (mut stdin_read, stdin_write) = tokio::io::duplex(stdin_buffer);

    let buf_state = Arc::new(Mutex::new(ChannelBufState::default()));
    let stderr = Arc::new(StderrTail::default());
    let channel_cancel = CancellationToken::new();
    let park_cancel = CancellationToken::new();
    let rx_finished = CancellationToken::new();
    let remote_closed_tok = CancellationToken::new();
    let force_close_tok = CancellationToken::new();

    let rx_state = Arc::clone(&buf_state);
    let rx_stderr = Arc::clone(&stderr);
    let rx_cancel = channel_cancel.clone();
    let rx_park = park_cancel.clone();
    let rx_done = rx_finished.clone();
    let rx_remote_closed = remote_closed_tok.clone();
    let rx_force_close = force_close_tok.clone();
    tokio::spawn(async move {
        // Hold the concurrency permit until `sshd` has sent `ChannelMsg::Close` (or the channel
        // terminates / drain timeout elapses) so we never open a replacement channel while OpenSSH
        // still counts the closing channel against `MaxSessions`.
        let _permit = permit;
        let mut stderr_buf = Vec::<u8>::new();
        let mut eof_marked = false;
        let mut remote_closed = false;
        let mark_eof = |eof_marked: &mut bool| {
            if !*eof_marked {
                *eof_marked = true;
                let mut state = rx_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.eof = true;
                if let Some(waker) = state.waker.take() {
                    waker.wake();
                }
            }
        };
        loop {
            let msg = tokio::select! {
                biased;
                () = rx_cancel.cancelled() => break,
                () = rx_park.cancelled() => break,
                msg = read_half.wait() => msg,
            };
            let Some(msg) = msg else {
                remote_closed = true;
                break;
            };
            match msg {
                ChannelMsg::Data { data } => {
                    if data.is_empty() {
                        continue;
                    }
                    let mut state = rx_state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if state.reader_dropped {
                        drop(state);
                        rx_cancel.cancel();
                        break;
                    }
                    if state.queue.len().saturating_add(data.len()) > receive_cap {
                        // Free what is queued at once, hand the reader the error, and close only
                        // this channel; the session and its other channels carry on.
                        drop(state);
                        fail_channel_reader(
                            &rx_state,
                            &rx_stderr,
                            io::Error::new(io::ErrorKind::InvalidData, overflow_message),
                        );
                        eof_marked = true;
                        rx_cancel.cancel();
                        break;
                    }
                    state.queue.push(&data);
                    drop(data);
                    if let Some(waker) = state.waker.take() {
                        waker.wake();
                    }
                }
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    push_stderr_bytes(&rx_stderr, &mut stderr_buf, &data);
                }
                ChannelMsg::Eof => {
                    mark_eof(&mut eof_marked);
                    rx_done.cancel();
                }
                ChannelMsg::Close => {
                    remote_closed = true;
                    break;
                }
                _ => {}
            }
        }
        if !stderr_buf.is_empty() {
            let text = String::from_utf8_lossy(&stderr_buf);
            rx_stderr.push_line(&text);
        }
        mark_eof(&mut eof_marked);
        rx_done.cancel();
        // Wait for `sshd` to send `SSH_MSG_CHANNEL_CLOSE` after `tx_task` sends `EOF`: `russh`
        // replies with its own `CHANNEL_CLOSE` and delivers `ChannelMsg::Close` here as soon as
        // OpenSSH has freed its `MaxSessions` slot. A remote that ignores EOF never closes, so
        // after the grace period the send task closes the channel itself. Exactly one of the two
        // tokens fires: the send task stops at whichever it sees first, and seeing "closed by the
        // remote" first would skip the close it still owes.
        let closed_cleanly = remote_closed
            || tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(msg) = read_half.wait().await {
                    if matches!(msg, ChannelMsg::Close) {
                        return true;
                    }
                }
                true
            })
            .await
            .unwrap_or(false);
        if closed_cleanly {
            rx_remote_closed.cancel();
        } else {
            rx_force_close.cancel();
        }
    });

    let tx_cancel = channel_cancel.clone();
    let tx_park = park_cancel.clone();
    let tx_remote_closed = remote_closed_tok;
    let tx_force_close = force_close_tok;
    let tx_state = Arc::clone(&buf_state);
    let tx_stderr = Arc::clone(&stderr);
    tokio::spawn(async move {
        let mut buf = vec![0u8; write_chunk];
        let mut stdin_open = true;
        loop {
            if !stdin_open {
                tokio::select! {
                    biased;
                    () = tx_force_close.cancelled() => {
                        let _ = tokio::time::timeout(Duration::from_secs(1), write_half.close()).await;
                        break;
                    }
                    () = tx_remote_closed.cancelled() => break,
                }
            }
            tokio::select! {
                biased;
                () = tx_force_close.cancelled() => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), write_half.close()).await;
                    break;
                }
                () = tx_remote_closed.cancelled() => break,
                () = tx_cancel.cancelled() => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), write_half.eof()).await;
                    stdin_open = false;
                }
                () = tx_park.cancelled() => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), write_half.eof()).await;
                    stdin_open = false;
                }
                read = stdin_read.read(&mut buf) => match read {
                    Ok(0) => {
                        let _ = tokio::time::timeout(Duration::from_secs(1), write_half.eof()).await;
                        stdin_open = false;
                    }
                    Ok(n) => {
                        // Never hang in `write_half.data` if the channel is cancelled or force-
                        // closed while the remote's send window is full (e.g. peer stopped reading).
                        let send_res = tokio::select! {
                            biased;
                            () = tx_force_close.cancelled() => {
                                let _ = tokio::time::timeout(Duration::from_secs(1), write_half.close()).await;
                                break;
                            }
                            () = tx_remote_closed.cancelled() => break,
                            () = tx_cancel.cancelled() => {
                                let _ = tokio::time::timeout(Duration::from_secs(1), write_half.eof()).await;
                                stdin_open = false;
                                continue;
                            }
                            () = tx_park.cancelled() => {
                                let _ = tokio::time::timeout(Duration::from_secs(1), write_half.eof()).await;
                                stdin_open = false;
                                continue;
                            }
                            outcome = send_chunk(&write_half, &buf[..n], send_stall_limit) => outcome,
                        };
                        match send_res {
                            SendOutcome::Sent => {}
                            SendOutcome::Failed => break,
                            SendOutcome::Stalled => {
                                let secs = send_stall_limit.unwrap_or_default().as_secs();
                                fail_channel_reader(
                                    &tx_state,
                                    &tx_stderr,
                                    io::Error::new(
                                        io::ErrorKind::TimedOut,
                                        format!(
                                            "The sealed tunnel was closed because the relay accepted no data for {secs} s."
                                        ),
                                    ),
                                );
                                tx_cancel.cancel();
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(1),
                                    write_half.close(),
                                )
                                .await;
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = tokio::time::timeout(Duration::from_secs(1), write_half.eof()).await;
                        stdin_open = false;
                    }
                }
            }
        }
    });

    RawStream {
        reader: Box::new(BoundedChannelReader {
            state: buf_state,
            cancel: channel_cancel.clone(),
        }),
        writer: Box::new(stdin_write),
        stderr: Some(stderr),
        cancel: channel_cancel.clone(),
        park: supports_park.then(|| park_cancel.clone()),
        guard: Some(Box::new(SshStreamGuard {
            cancel: channel_cancel,
            park: park_cancel,
            rx_finished,
        })),
    }
}

fn push_stderr_bytes(tail: &StderrTail, pending: &mut Vec<u8>, chunk: &[u8]) {
    for &byte in chunk {
        if byte == b'\n' {
            let text = String::from_utf8_lossy(pending);
            tail.push_line(&text);
            pending.clear();
        } else if pending.len() < 4096 {
            pending.push(byte);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn pinned_host_key_matches_exact_key_and_rejects_mismatch_with_fingerprint() {
        let good = DeviceKey::from_seed([1u8; 32]);
        let other = DeviceKey::from_seed([2u8; 32]);

        let pinned = parse_host_keys(&[good.public_key_line("tower").unwrap()]).unwrap();
        let good_presented = PublicKeyOrCertificate::from(good.private_key().public_key().clone());
        assert!(check_pinned_host_key(&good_presented, &pinned).is_ok());

        let bad_presented = PublicKeyOrCertificate::from(other.private_key().public_key().clone());
        let offered = check_pinned_host_key(&bad_presented, &pinned).unwrap_err();
        assert_eq!(offered, other.fingerprint());

        let err = host_key_mismatch_error("tower.example.net", 22, &offered, &pinned);
        assert_eq!(err.code, ErrorCode::Denied);
        assert!(err.message.contains(&offered), "{}", err.message);
        assert!(err.hint.is_some());
        let details = err.details.unwrap();
        assert_eq!(details["reason"], json!(REASON_HOST_KEY_MISMATCH));
        assert_eq!(details["offered"], json!(offered));
    }

    #[test]
    fn parse_host_keys_requires_at_least_one_valid_openssh_key() {
        assert_eq!(
            parse_host_keys(&[]).unwrap_err().code,
            ErrorCode::InvalidArgs
        );
        assert_eq!(
            parse_host_keys(&["not-a-key".to_owned()]).unwrap_err().code,
            ErrorCode::InvalidArgs
        );
    }

    #[test]
    fn host_key_algorithms_follow_canonical_order_and_support_exclusion() {
        // Valid NIST P-256 ECDSA public key (generator point) + Ed25519 public key.
        let ed = DeviceKey::from_seed([5u8; 32])
            .private_key()
            .public_key()
            .clone();
        let ecdsa = PublicKey::from_openssh(
            "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBGvC1z7tL0kP4c0L6K0d6O9u1nL2y2M9N5Z2G3m5e2d5M9Q2G4H7j8K1l2M3n4O5p6Q7r8S9t0U1v2W3x4Y5z6A=",
        );
        // Generate an actual valid ECDSA key via ssh_key::PrivateKey if needed, or test with
        // russh's own ed25519 + ecdsa test key.
        let ecdsa_key = match ecdsa {
            Ok(k) => k,
            Err(_) => {
                // Build a valid P-256 public key directly from the SEC1 generator point.
                let sec1 = [
                    0x04u8, 0x6b, 0x17, 0xd1, 0xf2, 0xe1, 0x2c, 0x42, 0x47, 0xf8, 0xbc, 0xe6, 0xe5,
                    0x63, 0xa4, 0x40, 0xf2, 0x77, 0x03, 0x7d, 0x81, 0x2d, 0xeb, 0x33, 0xa0, 0xf4,
                    0xa1, 0x39, 0x45, 0xd8, 0x98, 0xc2, 0x96, 0x4f, 0xe3, 0x42, 0xe2, 0xfe, 0x1a,
                    0x7f, 0x9b, 0x8e, 0xe7, 0xeb, 0x4a, 0x7c, 0x0f, 0x9e, 0x16, 0x2b, 0xce, 0x33,
                    0x57, 0x6b, 0x31, 0x5e, 0xce, 0xcb, 0xb6, 0x40, 0x68, 0x37, 0xbf, 0x51, 0xf5,
                ];
                let ecdsa_pub =
                    russh::keys::ssh_key::public::EcdsaPublicKey::from_sec1_bytes(&sec1).unwrap();
                PublicKey::from(russh::keys::ssh_key::public::KeyData::Ecdsa(ecdsa_pub))
            }
        };

        // Even when ECDSA is listed first in pins, Ed25519 is offered first.
        let algos = host_key_algorithms(&[ecdsa_key.clone(), ed.clone()], None);
        assert_eq!(
            algos,
            vec![
                Algorithm::Ed25519,
                Algorithm::Ecdsa {
                    curve: EcdsaCurve::NistP256
                }
            ]
        );

        // Excluding Ed25519 falls back to ECDSA only.
        let fallback = host_key_algorithms(&[ecdsa_key, ed.clone()], Some(HostKeyFamily::Ed25519));
        assert_eq!(
            fallback,
            vec![Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256
            }]
        );

        // No remaining supported algorithms fails cleanly with Unsupported.
        let err = build_ssh_config(
            &[ed],
            Some(HostKeyFamily::Ed25519),
            SshTimeouts::default(),
            SSH_CHANNEL_WINDOW_SIZE,
        )
        .err()
        .unwrap();
        assert_eq!(err.code, ErrorCode::Unsupported);
    }

    #[test]
    fn no_common_key_algorithm_maps_to_denied_host_key_mismatch() {
        let ed = DeviceKey::from_seed([6u8; 32])
            .private_key()
            .public_key()
            .clone();
        let mismatch = Arc::new(Mutex::new(None));
        let outcome = map_handshake_error(
            "tower.example.net",
            22,
            russh::Error::NoCommonAlgo {
                kind: AlgorithmKind::Key,
                ours: vec!["ssh-ed25519".to_owned()],
                theirs: vec!["ecdsa-sha2-nistp256".to_owned()],
            },
            &mismatch,
            &[ed],
        );
        let HandshakeAttemptError::Other(HostAttemptError::Failed(err)) = outcome else {
            panic!("expected denied error");
        };
        assert_eq!(err.code, ErrorCode::Denied);
        assert!(
            err.message.contains("ecdsa-sha2-nistp256"),
            "{}",
            err.message
        );
        assert!(err.message.contains("ssh-ed25519"), "{}", err.message);
        assert!(
            err.hint.as_deref().unwrap().contains("pinned host keys"),
            "{:?}",
            err.hint
        );
        assert_eq!(
            err.details.unwrap()["reason"],
            json!(REASON_HOST_KEY_MISMATCH)
        );
    }

    #[test]
    fn combine_failures_prioritizes_host_key_mismatch() {
        let ed = DeviceKey::from_seed([7u8; 32])
            .private_key()
            .public_key()
            .clone();
        let mismatch = host_key_mismatch_error("192.0.2.1", 22, "SHA256:badkey", &[ed]);
        let unreachable = ErrorBody::new(ErrorCode::Unreachable, "connection refused")
            .with_details(json!({"reason": REASON_UNREACHABLE}));

        let combined = combine_failures(vec![
            ("192.0.2.1".to_owned(), mismatch),
            ("198.51.100.1".to_owned(), unreachable),
        ]);
        assert_eq!(combined.code, ErrorCode::Denied);
        assert!(
            combined.message.contains("SHA256:badkey"),
            "{}",
            combined.message
        );
        let details = combined.details.unwrap();
        assert_eq!(details["reason"], json!(REASON_HOST_KEY_MISMATCH));
        assert_eq!(details["offered"], json!("SHA256:badkey"));
    }

    fn race_over(hosts: &[&str], port: u16) -> TcpRace {
        let target = SshTarget {
            hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
            port,
            user: "me".to_owned(),
            host_keys: Vec::new(),
        };
        TcpRace::new(&target, Duration::from_secs(30), ConnectPolicy::default())
    }

    #[tokio::test]
    async fn a_silent_address_costs_a_moment_and_not_its_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut race = race_over(&["192.0.2.1", "127.0.0.1"], port);
        // The first host never answers and never fails, as when its packets are dropped.
        race.waiting.pop_front();
        race.running.spawn(std::future::pending());

        let started = Instant::now();
        let (host, addr, _tcp) = tokio::time::timeout(Duration::from_secs(20), race.next())
            .await
            .expect("the second host answers while the first is silent")
            .unwrap();
        assert_eq!((host, addr.port()), (1, port));
        assert!(
            started.elapsed() >= CONNECT_STAGGER,
            "the first host gets a head start"
        );
    }

    #[tokio::test]
    async fn the_next_host_is_left_alone_while_the_first_answers_in_time() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut race = race_over(&["127.0.0.1", "192.0.2.1"], port);
        // Starting late on a busy machine must not look like a slow first host.
        race.last_start = Instant::now() + Duration::from_secs(60);
        let (host, _, _tcp) = race.next().await.unwrap();
        assert_eq!(host, 0);
        assert!(matches!(race.waiting.front(), Some((1, TcpStep::Resolve))));
    }

    #[tokio::test]
    async fn every_host_that_failed_is_named_in_order() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut race = race_over(&["127.0.0.1", "127.0.0.1"], port);
        assert!(race.next().await.is_none());
        race.failed(
            1,
            "198.51.100.1:22".to_owned(),
            ErrorBody::new(ErrorCode::Timeout, "silent"),
        );
        let failures = race.into_failures();
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].1.code, ErrorCode::Unreachable);
        assert!(failures[0].1.message.contains("Could not connect to"));
        assert!(failures[1].1.message.contains("198.51.100.1:22: silent"));
    }

    #[tokio::test]
    async fn learned_connect_policy_refuses_disallowed_resolved_addresses_before_tcp() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        use tokio::net::TcpListener;

        let bad_ips = [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::BROADCAST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            IpAddr::V6("fe80::1".parse().unwrap()),
            IpAddr::V6("ff02::1".parse().unwrap()),
            IpAddr::V6("::127.0.0.1".parse().unwrap()),
            IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
            IpAddr::V6("::169.254.169.254".parse().unwrap()),
        ];
        for ip in bad_ips {
            let err = filter_resolved_addrs(
                "rebind.example.net",
                22,
                vec![SocketAddr::new(ip, 22)],
                false,
            )
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied, "expected Denied for {ip}");
            assert_eq!(err.details.unwrap()["reason"], json!("disallowed_address"));
        }

        // Mixed resolved list drops disallowed addresses and keeps allowed ones.
        let kept = filter_resolved_addrs(
            "dual.example.net",
            22,
            vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 22),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 22),
            ],
            false,
        )
        .unwrap();
        assert_eq!(
            kept,
            vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
                22
            )]
        );

        // Live pre-connect check: bind a loopback listener and verify learned connect refuses
        // `localhost` before accepting any TCP connection when allow_loopback is false.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accepted_bg = Arc::clone(&accepted);
        let accept_task = tokio::spawn(async move {
            if listener.accept().await.is_ok() {
                accepted_bg.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let key = DeviceKey::from_seed([9u8; 32]);
        let host_key = DeviceKey::from_seed([10u8; 32])
            .public_key_line("h")
            .unwrap();
        let target = SshTarget {
            hosts: vec!["localhost".to_owned()],
            port,
            user: "me".to_owned(),
            host_keys: vec![host_key],
        };
        let Err(err) = open_with_policy(
            "rebind",
            &target,
            &key,
            Subcommand::Rpc,
            SshTimeouts::default(),
            ConnectPolicy {
                restrict_resolved_addrs: true,
                allow_loopback: false,
            },
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected learned loopback connect to be refused");
        };
        assert_eq!(err.code, ErrorCode::Denied, "{err}");
        assert_eq!(err.details.unwrap()["reason"], json!("disallowed_address"));
        assert!(
            !accepted.load(std::sync::atomic::Ordering::SeqCst),
            "TCP connection must never be opened to a disallowed resolved address"
        );
        accept_task.abort();
    }

    #[tokio::test]
    async fn channel_open_retry_rides_out_sshd_reap_delay_past_160ms() {
        let started = std::time::Instant::now();
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let res = open_channel_with_retry(|| {
            let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                // Simulate sshd taking 250 ms to finish reaping a closed session slot.
                if started.elapsed() < Duration::from_millis(250) {
                    Err(StreamOpenError::ChannelRefused(ErrorBody::new(
                        ErrorCode::Busy,
                        format!("channel refused on attempt {n}"),
                    )))
                } else {
                    Ok("opened")
                }
            }
        })
        .await;
        assert_eq!(
            res.ok(),
            Some("opened"),
            "channel-open retries should outlast a 250 ms sshd reap window"
        );
    }

    #[test]
    fn slab_queue_keeps_order_and_holds_at_most_two_slabs_beyond_its_bytes() {
        let mut queue = SlabQueue::default();
        let mut expected = std::collections::VecDeque::new();
        let mut next = 0u8;
        let mut out = vec![0u8; 3 * RECEIVE_SLAB_BYTES];
        // Mixed packet sizes, including single bytes and packets larger than a slab, read back in
        // uneven pieces.
        for (round, size) in [1, 7, 1, 40_000, 1, 70_000, 3, 65_536, 1, 1, 200_000]
            .into_iter()
            .enumerate()
        {
            let packet: Vec<u8> = (0..size)
                .map(|_| {
                    next = next.wrapping_add(1);
                    next
                })
                .collect();
            queue.push(&packet);
            expected.extend(packet);
            let held: usize = queue.slabs.iter().map(Vec::capacity).sum();
            assert!(held <= queue.len() + 2 * RECEIVE_SLAB_BYTES);
            assert_eq!(queue.len(), expected.len());

            let want = (round * 9_000 + 1).min(out.len());
            let mut buf = ReadBuf::new(&mut out[..want]);
            let got = queue.read_into(&mut buf);
            let taken: Vec<u8> = expected.drain(..got).collect();
            assert_eq!(buf.filled(), taken.as_slice());
            let held: usize = queue.slabs.iter().map(Vec::capacity).sum();
            assert!(held <= queue.len() + 2 * RECEIVE_SLAB_BYTES);
        }
        while queue.len() > 0 {
            let mut buf = ReadBuf::new(&mut out);
            let got = queue.read_into(&mut buf);
            let taken: Vec<u8> = expected.drain(..got).collect();
            assert_eq!(buf.filled(), taken.as_slice());
        }
        assert!(expected.is_empty());
        // Fully read, the queue keeps one slab for reuse and nothing more.
        assert!(queue.slabs.len() <= 1);
        queue.clear();
        assert!(queue.slabs.is_empty());
    }

    #[test]
    fn tunnel_buffer_cap_covers_every_inner_window_with_headroom() {
        // One RPC channel plus eight stream channels, each granted a 2 MiB window.
        assert_eq!(MAX_INNER_CHANNELS, 9);
        let most_unread = MAX_INNER_CHANNELS * INNER_SSH_CHANNEL_WINDOW_SIZE as usize;
        assert_eq!(most_unread, 18 * 1024 * 1024);
        assert!(
            TUNNEL_BUFFER_CAP >= most_unread + 4 * 1024 * 1024,
            "the tunnel cap must hold every inner window plus framing headroom"
        );
        assert_eq!(TUNNEL_BUFFER_CAP, 24 * 1024 * 1024);
    }

    #[test]
    fn tunnel_send_stall_limit_follows_the_keepalive_budget() {
        assert_eq!(
            tunnel_send_stall_limit(SshTimeouts::default()),
            Duration::from_secs(60)
        );
        let quick = SshTimeouts {
            keepalive_interval: Some(Duration::from_secs(1)),
            keepalive_max: 2,
            ..SshTimeouts::default()
        };
        assert_eq!(tunnel_send_stall_limit(quick), Duration::from_secs(3));
        let off = SshTimeouts {
            keepalive_interval: None,
            ..SshTimeouts::default()
        };
        assert_eq!(
            tunnel_send_stall_limit(off),
            DEFAULT_TUNNEL_SEND_STALL_LIMIT
        );
    }
}

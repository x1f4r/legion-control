//! Local SSH loopback tunnel (`op: "tunnel"`) for end-to-end encrypted ("sealed") sessions.
//!
//! When a controller app cannot reach a fleet target directly, it asks a relay to open
//! `{"protocol":1,"op":"tunnel"}` on the target. The target connects strictly to its own `sshd`
//! (`127.0.0.1:<port>` first, falling back to its own advertised addresses from `node.toml` /
//! Tailscale / hostname — never any address from the request), replies `{"tunnel":true}\n`, and
//! copies raw bytes bidirectionally with bounded buffers, live revocation checks, and no idle
//! timeout. Everything inside the tunnel is authenticated by the target's `sshd` against the
//! device's own key and forced command.

use std::collections::HashSet;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use legion_core::config::{ConfigStore, NodeFile};
use legion_core::policy::Policy;
use legion_core::{CancellationToken, Door};
use legion_os::net_addr::InterfaceAddr;
use legion_proto::{ErrorBody, ErrorCode};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::mpsc as async_mpsc;

use crate::stream::{
    ActsAs, Host, OUTPUT_BUFFER, QUEUED_CHUNKS, StreamServeOptions, check_pairing_not_revoked,
    gone, line, machine_or, record, reply_error,
};
use crate::stream_relay::{
    RelayAuthCheck, RelayAuthTarget, RelayRevokeWatchdog, RuntimeChoice, client_gone_error,
    relay_shutdown_error,
};

/// Machine-readable reason returned in `details.reason` when this node cannot reach its own `sshd`.
pub(crate) const REASON_OWN_SSHD_UNREACHABLE: &str = "own_sshd_unreachable";

/// Timeout for connecting to the node's own loopback (`127.0.0.1` / `[::1]`) SSH server.
const SELF_LOOPBACK_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Timeout per fallback address when `sshd` is not listening on loopback.
const SELF_ADDR_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum fallback socket addresses attempted after loopback fails.
const MAX_SELF_FALLBACK_ADDRS: usize = 16;
/// Grace period waiting for the tunnel writer task to finish after the read side ends.
const TUNNEL_WRITER_JOIN_GRACE: Duration = Duration::from_millis(200);

/// Refuses any destination or unknown field in a `tunnel` header.
///
/// Only `protocol`, `op`, and (when present) `as` are accepted; `host`, `port`, `path`, or any
/// other field is rejected with `invalid_args`.
pub(crate) fn validate_tunnel_fields(fields: &Map<String, Value>) -> Result<(), ErrorBody> {
    let mut unexpected: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|k| !matches!(*k, "protocol" | "op" | "as"))
        .collect();
    if unexpected.is_empty() {
        return Ok(());
    }
    unexpected.sort_unstable();
    Err(ErrorBody::new(
        ErrorCode::InvalidArgs,
        format!(
            "The tunnel operation accepts no destination or extra fields (unexpected: {}).",
            unexpected.join(", ")
        ),
    )
    .with_hint(
        "Send {\"protocol\":1,\"op\":\"tunnel\"} with no host, port, path, or other fields.",
    ))
}

/// Checks whether a caller may open a top-level `op: "tunnel"` on this target node.
///
/// Only a delegating relay (never an HTTP door, never a paired device directly, and never a bare
/// non-delegated call without `as`) carrying a non-`nobody` principal in `as` may open one. How
/// that relay logged in does not matter here: a restricted `legion gate` key pinned to a delegating
/// principal passes like a plain login, because the tunnel reaches only this machine's own sshd.
pub(crate) fn authorise_tunnel_target(
    host: &Host,
    config: &ConfigStore,
    pinned: Option<&str>,
    door: Door,
    pairing_id: Option<&str>,
    as_principal: Option<&str>,
) -> Result<String, (Option<String>, ErrorBody)> {
    if door == Door::Http {
        return Err((
            pinned.map(str::to_owned),
            ErrorBody::new(
                ErrorCode::Denied,
                "HTTP tokens cannot open a stream tunnel.",
            )
            .with_hint("Sealed sessions are opened over SSH by a paired device through a relay.")
            .with_details(json!({ "reason": "tunnel_requires_pairing" }))
            .with_machine(host.name()),
        ));
    }
    if pairing_id.is_some() {
        return Err((
            pinned.map(str::to_owned),
            ErrorBody::new(
                ErrorCode::Denied,
                "Paired devices cannot open a direct stream tunnel on this machine.",
            )
            .with_hint(
                "Connect to this machine over SSH directly, or send op:\"relay\" with op:\"tunnel\" targeting another fleet machine.",
            )
            .with_details(json!({ "reason": "tunnel_requires_relay" }))
            .with_machine(host.name()),
        ));
    }
    let policy = config
        .get::<Policy>()
        .map_err(|error| (pinned.map(str::to_owned), machine_or(error, host.name())))?;
    let caller = pinned.unwrap_or_else(|| policy.default_principal());
    let (_, caller_role) = policy.role_of(caller);
    if !caller_role.delegate {
        return Err((
            Some(caller.to_owned()),
            ErrorBody::new(
                ErrorCode::Denied,
                format!(
                    "{caller} may not open a direct stream tunnel; only a delegating relay may open one on behalf of a device."
                ),
            )
            .with_hint("Direct tunnel streams are reserved for fleet relays forwarding a paired device's sealed session.")
            .with_details(json!({ "reason": "tunnel_requires_delegate" }))
            .with_machine(host.name()),
        ));
    }
    if as_principal.is_none() {
        return Err((
            Some(caller.to_owned()),
            ErrorBody::new(
                ErrorCode::Denied,
                "Opening a direct stream tunnel requires a delegated `as` principal from a relaying machine.",
            )
            .with_hint("Connect over SSH directly instead of opening a bare tunnel.")
            .with_details(json!({ "reason": "tunnel_requires_relay" }))
            .with_machine(host.name()),
        ));
    }
    let principal = policy
        .resolve(as_principal, pinned)
        .map_err(|error| (Some(caller.to_owned()), machine_or(error, host.name())))?;
    if let Some(refused) = policy.refused_role(&principal) {
        return Err((
            Some(principal.clone()),
            ErrorBody::new(
                ErrorCode::Denied,
                format!(
                    "{principal} has {} and may not open a stream tunnel.",
                    refused.role
                ),
            )
            .with_hint(refused.hint)
            .with_machine(host.name()),
        ));
    }
    Ok(principal)
}

/// Checks whether a caller may open `op: "relay"` wrapping `op: "tunnel"` on this relay node.
///
/// Which rule applies follows from how the session reached this machine, never from the request's
/// own fields (`hops` included):
///
/// - HTTP tokens are always refused.
/// - A session through `legion gate` (a device key or a hand-written restricted key) is a first
///   hop: it needs a live device pairing (`--pairing`) whose resolved principal does not have the
///   `nobody` role. Without a pairing it is refused, so a fleet machine that reaches this one
///   through a restricted `legion gate --as owner` key can be a tunnel's target but not a relay
///   in the middle of a chain.
/// - Any other session came in through this machine's own login, as a relay from another fleet
///   machine does: it needs a delegating caller carrying a non-`nobody` principal in `as`, the
///   same rule as at the target. The owner's own OpenSSH session looks the same and passes too;
///   it can already reach this machine's sshd itself.
pub(crate) fn authorise_tunnel_relay(
    host: &Host,
    config: &ConfigStore,
    pinned: Option<&str>,
    door: Door,
    pairing_id: Option<&str>,
    as_principal: Option<&str>,
) -> Result<String, (Option<String>, ErrorBody)> {
    if door == Door::Http {
        return Err((
            pinned.map(str::to_owned),
            ErrorBody::new(
                ErrorCode::Denied,
                "HTTP tokens cannot open a relayed stream tunnel.",
            )
            .with_hint("Sealed sessions are opened over SSH by a paired device (`legion gate`).")
            .with_details(json!({ "reason": "tunnel_requires_pairing" }))
            .with_machine(host.name()),
        ));
    }
    if let Some(pid) = pairing_id {
        if let Err(error) = check_pairing_not_revoked(config, pid) {
            return Err((pinned.map(str::to_owned), machine_or(error, host.name())));
        }
        let policy = config
            .get::<Policy>()
            .map_err(|error| (pinned.map(str::to_owned), machine_or(error, host.name())))?;
        let principal = policy.resolve(as_principal, pinned).map_err(|error| {
            let caller =
                pinned.map_or_else(|| policy.default_principal().to_owned(), str::to_owned);
            (Some(caller), machine_or(error, host.name()))
        })?;
        if let Some(refused) = policy.refused_role(&principal) {
            return Err((
                Some(principal.clone()),
                ErrorBody::new(
                    ErrorCode::Denied,
                    format!(
                        "{principal} has {} and may not open a stream tunnel.",
                        refused.role
                    ),
                )
                .with_hint(refused.hint)
                .with_machine(host.name()),
            ));
        }
        return Ok(principal);
    }

    // Without `as` the caller forwards no device's session, so it would be the first hop, which
    // only a paired device may be.
    if door == Door::Ssh || as_principal.is_none() {
        return Err((pinned.map(str::to_owned), unpaired_gate_tunnel_error(host)));
    }

    // Node-to-node: the same rule as at the target, a delegating caller carrying a non-`nobody`
    // principal in `as`.
    authorise_tunnel_target(host, config, pinned, door, None, as_principal)
}

/// Refusal for a relayed tunnel that would start here without a paired device: a `legion gate`
/// session without a pairing, or a request that forwards no device in `as`.
fn unpaired_gate_tunnel_error(host: &Host) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Denied,
        "Opening a stream tunnel requires a live paired device session.",
    )
    .with_hint(
        "Only paired devices entering via `legion gate --pairing` may start a sealed tunnel.",
    )
    .with_details(json!({ "reason": "tunnel_requires_pairing" }))
    .with_machine(host.name())
}

/// Serves a local `op: "tunnel"` operation: connects to this node's own `sshd`, writes
/// `{"tunnel":true}\n`, and copies raw bytes in both directions until either side closes or access
/// is revoked.
#[allow(clippy::too_many_arguments)]
pub(crate) fn serve_tunnel<R: Read + Send + 'static, W: Write>(
    host: &Host,
    pinned: Option<&str>,
    door: Door,
    device: Option<&str>,
    options: &StreamServeOptions,
    as_principal: Option<String>,
    recorded: Value,
    started: Instant,
    mut input: BufReader<R>,
    mut output: BufWriter<W>,
) -> Result<(), ErrorBody> {
    let config = Arc::new(ConfigStore::new(host.paths().config_dir()));
    let principal = match authorise_tunnel_target(
        host,
        &config,
        pinned,
        door,
        options.pairing_id.as_deref(),
        as_principal.as_deref(),
    ) {
        Ok(principal) => principal,
        Err((principal, error)) => {
            let _ = reply_error(&mut output, &error);
            record(
                host,
                principal,
                door,
                device,
                "stream.tunnel",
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
            record(
                host,
                Some(principal),
                door,
                device,
                "stream.tunnel",
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };

    let auth_check = RelayAuthCheck::new(
        host,
        Arc::clone(&config),
        ActsAs::new(pinned, as_principal.as_deref(), &principal),
        options,
        RelayAuthTarget::Tunnel,
    );
    let _watchdog = RelayRevokeWatchdog::start(auth_check.clone());

    let handle = rt.handle().clone();
    let outcome = handle.block_on(async move {
        let tcp = match connect_self_sshd(host, &config, options, &auth_check).await {
            Ok(tcp) => tcp,
            Err(error) => {
                let error = machine_or(error, host.name());
                let _ = reply_error(&mut output, &error);
                return Err(error);
            }
        };

        if let Err(err) =
            line(&mut output, &json!({ "tunnel": true })).and_then(|()| output.flush())
        {
            drop(tcp);
            return Err(machine_or(gone(&err), host.name()));
        }

        let (mut tcp_read, mut tcp_write) = tcp.into_split();
        let (chunk_tx, mut chunk_rx) = async_mpsc::channel::<Vec<u8>>(QUEUED_CHUNKS);
        let stop_tunnel = CancellationToken::new();
        let reader_stop = stop_tunnel.clone();
        let reader_revoke = auth_check.revoke_token().clone();

        // Read client bytes on a dedicated OS thread from the existing `BufReader` so any bytes
        // already buffered after the header line are preserved verbatim, and returning early on
        // target EOF or revocation never blocks on client stdin.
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

        let writer_stop = stop_tunnel.clone();
        let writer_shutdown = options.shutdown.clone();
        let writer_client_gone = options.client_gone.clone();
        let writer_auth = auth_check.clone();
        let writer_revoke = auth_check.revoke_token().clone();
        let mut writer_task = tokio::spawn(async move {
            let mut since_check = 0u64;
            let mut clean_eof = false;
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
                    () = writer_stop.cancelled() => break,
                    () = async {
                        match writer_shutdown.as_ref() {
                            Some(tok) => tok.cancelled().await,
                            None => std::future::pending().await,
                        }
                    } => break,
                    () = writer_revoke.cancelled() => break,
                    () = async {
                        match writer_client_gone.as_ref() {
                            Some(tok) => tok.cancelled().await,
                            None => std::future::pending().await,
                        }
                    } => break,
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
                                tcp_write.write_all(&bytes).await?;
                                tcp_write.flush().await
                            } => res.is_ok(),
                        };
                        if !write_ok {
                            break;
                        }
                        since_check = since_check.saturating_add(chunk_len);
                    }
                    None => {
                        clean_eof = true;
                        break;
                    }
                }
            }
            if clean_eof || writer_stop.is_cancelled() || writer_revoke.is_cancelled() {
                let _ = tcp_write.shutdown().await;
            }
            drop(tcp_write);
        });

        let mut buf = vec![0u8; OUTPUT_BUFFER];
        let mut since_check = 0u64;
        let read_outcome: Result<(), ErrorBody> = loop {
            if let Err(err) = auth_check.maybe_recheck_async(&mut since_check, None).await {
                break Err(err);
            }
            enum ReadEvent {
                Data(std::io::Result<usize>),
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
                res = tcp_read.read(&mut buf) => ReadEvent::Data(res),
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
                        ErrorCode::Unreachable,
                        format!("Reading from local SSH server failed: {err}."),
                    )
                    .with_machine(host.name()));
                }
            }
        };

        stop_tunnel.cancel();
        drop(tcp_read);
        if tokio::time::timeout(TUNNEL_WRITER_JOIN_GRACE, &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
            let _ = writer_task.await;
        }
        match (read_outcome, auth_check.denied_error()) {
            (Err(_), Some(denied)) => Err(denied),
            (other, _) => other,
        }
    });

    record(
        host,
        Some(principal),
        door,
        device,
        "stream.tunnel",
        recorded,
        started,
        &outcome,
    );
    outcome
}

/// The address a tunnel may dial for `ip`, or `None` when `ip` is not this machine.
///
/// An IPv4-mapped IPv6 address is first read as the IPv4 address it carries. The address must then
/// be one that an interface holds right now (`assigned`), or, for loopback only, fall inside a
/// listed loopback network: Linux lists `127.0.0.1/8` and answers on all of it, so an sshd with
/// `ListenAddress 127.0.0.2` counts. Unspecified, multicast, broadcast, and IPv4-compatible IPv6
/// (`::a.b.c.d`) addresses are refused outright, whatever the list says.
pub(crate) fn tunnel_dial_ip(ip: IpAddr, assigned: &[InterfaceAddr]) -> Option<IpAddr> {
    let ip = ip.to_canonical();
    if ip.is_unspecified() || ip.is_multicast() {
        return None;
    }
    match ip {
        IpAddr::V4(v4) if v4.is_broadcast() => return None,
        IpAddr::V6(v6) if !v6.is_loopback() && v6.segments()[..6] == [0; 6] => return None,
        _ => {}
    }
    assigned
        .iter()
        .any(|held| {
            let addr = held.addr.to_canonical();
            addr == ip || (ip.is_loopback() && addr.is_loopback() && same_network(addr, ip, held))
        })
        .then_some(ip)
}

/// Whether `ip` lies in the network `held` reaches with `addr` (its canonical form).
fn same_network(addr: IpAddr, ip: IpAddr, held: &InterfaceAddr) -> bool {
    match (addr, ip) {
        (IpAddr::V4(net), IpAddr::V4(ip)) => {
            // A mapped entry's prefix counts the 96 bits in front of the IPv4 address.
            let prefix = if held.addr.is_ipv6() {
                held.prefix.saturating_sub(96)
            } else {
                held.prefix
            };
            let mask = u32::MAX
                .checked_shl(32 - u32::from(prefix.min(32)))
                .unwrap_or(0);
            u32::from(net) & mask == u32::from(ip) & mask
        }
        (IpAddr::V6(net), IpAddr::V6(ip)) => {
            let mask = u128::MAX
                .checked_shl(128 - u32::from(held.prefix.min(128)))
                .unwrap_or(0);
            u128::from(net) & mask == u128::from(ip) & mask
        }
        _ => false,
    }
}

async fn connect_self_sshd(
    host: &Host,
    config: &ConfigStore,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
) -> Result<TcpStream, ErrorBody> {
    connect_self_sshd_with(
        host,
        config,
        options,
        auth_check,
        legion_os::net_addr::assigned_addresses,
        TcpStream::connect,
    )
    .await
}

/// Like [`connect_self_sshd`], connecting with `dial` and reading this machine's interface
/// addresses from `assigned_addrs` once `127.0.0.1` and `::1` have failed.
async fn connect_self_sshd_with<F, D>(
    host: &Host,
    config: &ConfigStore,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    assigned_addrs: F,
    dial: D,
) -> Result<TcpStream, ErrorBody>
where
    F: FnOnce() -> Vec<InterfaceAddr>,
    D: AsyncFn(SocketAddr) -> std::io::Result<TcpStream>,
{
    let node_file = config
        .get::<NodeFile>()
        .map_err(|err| machine_or(err, host.name()))?;
    let port = legion_tools::device::self_ssh_port(&node_file)
        .map_err(|err| machine_or(err, host.name()))?;

    let loopback_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let loopback_v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port);
    let mut errors: Vec<String> = Vec::new();
    let mut tried = HashSet::new();

    for loopback in [loopback_v4, loopback_v6] {
        tried.insert(loopback);
        match connect_one_self_addr(
            loopback,
            SELF_LOOPBACK_CONNECT_TIMEOUT,
            host,
            options,
            auth_check,
            &dial,
        )
        .await
        {
            Ok(tcp) => return Ok(tcp),
            Err(SelfConnectErr::Terminal(err)) => return Err(err),
            Err(SelfConnectErr::Failed(msg)) => errors.push(format!("{loopback}: {msg}")),
        }
    }

    let resolve_cancel = CancellationToken::new();
    let advertised = tokio::select! {
        biased;
        () = async {
            match options.shutdown.as_ref() {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        } => {
            resolve_cancel.cancel();
            return Err(relay_shutdown_error(host.name()));
        }
        () = auth_check.revoke_token().cancelled() => {
            resolve_cancel.cancel();
            return Err(auth_check.denied_or_generic());
        }
        () = async {
            match options.client_gone.as_ref() {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        } => {
            resolve_cancel.cancel();
            return Err(client_gone_error(host.name()));
        }
        res = legion_tools::device::resolve_self_ssh_hosts(&node_file, resolve_cancel.clone()) => res,
    };

    if let Ok(hosts) = advertised {
        let assigned = assigned_addrs();
        let mut fallback_addrs = Vec::new();
        for name in hosts {
            let trimmed = name
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(&name);
            let looked_up = tokio::select! {
                biased;
                () = async {
                    match options.shutdown.as_ref() {
                        Some(tok) => tok.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => return Err(relay_shutdown_error(host.name())),
                () = auth_check.revoke_token().cancelled() => return Err(auth_check.denied_or_generic()),
                () = async {
                    match options.client_gone.as_ref() {
                        Some(tok) => tok.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => return Err(client_gone_error(host.name())),
                res = tokio::time::timeout(SELF_ADDR_CONNECT_TIMEOUT, lookup_host((trimmed, port))) => res,
            };
            match looked_up {
                Ok(Ok(iter)) => {
                    for resolved in iter {
                        let Some(ip) = tunnel_dial_ip(resolved.ip(), &assigned) else {
                            if tried.insert(resolved) {
                                errors.push(format!("{resolved}: skipped (not a local address)"));
                            }
                            continue;
                        };
                        // Dial a mapped address as the IPv4 address it carries; keep an IPv6
                        // address as resolved, with its scope.
                        let addr = if ip == resolved.ip() {
                            resolved
                        } else {
                            SocketAddr::new(ip, port)
                        };
                        if !tried.insert(addr) {
                            continue;
                        }
                        fallback_addrs.push(addr);
                        if fallback_addrs.len() >= MAX_SELF_FALLBACK_ADDRS {
                            break;
                        }
                    }
                }
                Ok(Err(err)) => errors.push(format!("{name}:{port}: {err}")),
                Err(_) => errors.push(format!("{name}:{port}: timed out resolving")),
            }
            if fallback_addrs.len() >= MAX_SELF_FALLBACK_ADDRS {
                break;
            }
        }

        for addr in fallback_addrs {
            match connect_one_self_addr(
                addr,
                SELF_ADDR_CONNECT_TIMEOUT,
                host,
                options,
                auth_check,
                &dial,
            )
            .await
            {
                Ok(tcp) => return Ok(tcp),
                Err(SelfConnectErr::Terminal(err)) => return Err(err),
                Err(SelfConnectErr::Failed(msg)) => errors.push(format!("{addr}: {msg}")),
            }
        }
    }

    Err(ErrorBody::new(
        ErrorCode::Unreachable,
        format!(
            "{} could not reach its own SSH server on port {port} ({}).",
            host.name(),
            errors.join("; ")
        ),
    )
    .with_hint(
        "Check that sshd is running on this machine and matches `[devices] port` / `[devices] hosts` in node.toml.",
    )
    .with_details(json!({ "reason": REASON_OWN_SSHD_UNREACHABLE }))
    .with_machine(host.name()))
}

enum SelfConnectErr {
    Terminal(ErrorBody),
    Failed(String),
}

async fn connect_one_self_addr<D>(
    addr: SocketAddr,
    timeout: Duration,
    host: &Host,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    dial: &D,
) -> Result<TcpStream, SelfConnectErr>
where
    D: AsyncFn(SocketAddr) -> std::io::Result<TcpStream>,
{
    tokio::select! {
        biased;
        () = async {
            match options.shutdown.as_ref() {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        } => Err(SelfConnectErr::Terminal(relay_shutdown_error(host.name()))),
        () = auth_check.revoke_token().cancelled() => {
            Err(SelfConnectErr::Terminal(auth_check.denied_or_generic()))
        }
        () = async {
            match options.client_gone.as_ref() {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        } => Err(SelfConnectErr::Terminal(client_gone_error(host.name()))),
        res = tokio::time::timeout(timeout, dial(addr)) => match res {
            Ok(Ok(tcp)) => {
                let _ = tcp.set_nodelay(true);
                Ok(tcp)
            }
            Ok(Err(err)) => Err(SelfConnectErr::Failed(err.to_string())),
            Err(_) => Err(SelfConnectErr::Failed("timed out".to_owned())),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{BufRead, BufReader, Cursor, Read, Write};
    use std::net::{TcpListener, TcpStream as StdTcpStream};
    use std::thread;
    use std::time::Duration;

    use legion_core::{Door, Paths};
    use legion_proto::ErrorCode;
    use serde_json::{Value, json};

    use super::*;
    use crate::stream::{
        CAP_STREAM_RELAY_TUNNEL, CAP_STREAM_TUNNEL, Host, STREAM_PROTOCOL, StreamServeOptions,
        serve_with_options,
    };

    fn make_host(dir: &std::path::Path, name: &str, port: u16, hosts: &[&str]) -> Host {
        let paths = Paths::from_explicit_home(dir).unwrap();
        fs::create_dir_all(paths.config_dir()).unwrap();
        fs::create_dir_all(paths.state_dir()).unwrap();
        let hosts_toml: Vec<String> = hosts.iter().map(|h| format!("{h:?}")).collect();
        fs::write(
            paths.config_file("node.toml"),
            format!(
                "name = {name:?}\n\n[devices]\nport = {port}\nhosts = [{}]\n",
                hosts_toml.join(", ")
            ),
        )
        .unwrap();
        fs::write(
            paths.config_file("policy.toml"),
            "default = \"owner\"\n\n\
             [principals.minimal]\nrole = \"meta_only\"\n\n\
             [roles.meta_only]\nallow = [\"meta.whoami\"]\n\n\
             [principals.blocked]\nrole = \"nobody\"\n\n\
             [principals.newer]\nrole = \"refused\"\n\n\
             [roles.refused]\nallow = [\"*\"]\ndeny = [\"effect:future\"]\n",
        )
        .unwrap();
        Host::new(paths, name)
    }

    fn spawn_echo_server(bind: &str) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind((bind, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                let _ = conn.set_nodelay(true);
                let mut buf = [0u8; 4096];
                while let Ok(n) = conn.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if conn.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        });
        (port, handle)
    }

    /// Answers the first connection with the first bytes it sends.
    fn echo_once(listener: TcpListener) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                let mut buf = [0u8; 256];
                if let Ok(n) = conn.read(&mut buf)
                    && n > 0
                {
                    let _ = conn.write_all(&buf[..n]);
                }
            }
        })
    }

    fn tcp_pair() -> (StdTcpStream, StdTcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = StdTcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        let _ = client.set_nodelay(true);
        let _ = server.set_nodelay(true);
        (client, server)
    }

    #[test]
    fn validate_tunnel_fields_rejects_destination_and_extra_fields() {
        let ok_min = json!({"protocol": 1, "op": "tunnel"})
            .as_object()
            .unwrap()
            .clone();
        assert!(validate_tunnel_fields(&ok_min).is_ok());

        let ok_as = json!({"protocol": 1, "op": "tunnel", "as": "owner"})
            .as_object()
            .unwrap()
            .clone();
        assert!(validate_tunnel_fields(&ok_as).is_ok());

        for field in ["host", "port", "path", "addr", "on", "target", "keep_open"] {
            let mut obj = ok_min.clone();
            obj.insert(field.to_owned(), json!("127.0.0.1"));
            let err = validate_tunnel_fields(&obj).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgs, "field {field}");
            assert!(err.message.contains(field), "{err}");
            assert!(err.hint.is_some());
        }
    }

    #[test]
    fn relayed_tunnel_admission_refuses_http_tokens_and_removed_pairings() {
        let dir = tempfile::tempdir().unwrap();
        let host = make_host(dir.path(), "tower", 22, &["127.0.0.1"]);
        let pairing = "0123456789abcdef0123456789abcdef";
        fs::write(
            host.paths().config_file("devices.toml"),
            format!(
                "version = 1\n\n[removed.{pairing}]\nname = \"phone\"\nprincipal = \"owner\"\n\
                 removed_at = \"2026-11-24T10:00:00Z\"\nremoved_on = \"tower\"\n"
            ),
        )
        .unwrap();
        let config = ConfigStore::new(host.paths().config_dir());

        // An HTTP token never opens a relayed tunnel, whatever pairing it names.
        let (_, err) =
            authorise_tunnel_relay(&host, &config, None, Door::Http, Some(pairing), None)
                .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{err:?}");
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("tunnel_requires_pairing")),
            "{err:?}"
        );

        // Nor does a removed pairing over SSH, even while its old session is still open.
        let (_, err) =
            authorise_tunnel_relay(&host, &config, None, Door::Stream, Some(pairing), None)
                .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{err:?}");
        assert!(err.message.contains("removed"), "{err:?}");
        assert!(err.hint.is_some(), "{err:?}");
    }

    #[test]
    fn a_stream_is_refused_for_what_keeps_its_device_from_connecting() {
        const PAIRING: &str = "0123456789abcdef0123456789abcdef";
        let dir = tempfile::tempdir().unwrap();
        let host = make_host(dir.path(), "tower", 22, &["127.0.0.1"]);
        let file = dir.path().join("a.txt");
        fs::write(&file, "text").unwrap();
        let write_devices = |paired_by: &str, flags: &str| {
            let at = "2026-11-24T10:00:00Z";
            let key = legion_tools::device::keys::ed25519_public_key_from_seed(&[0x0c; 32]);
            let text = format!(
                "version = 1\n\n[devices.{PAIRING}]\nname = \"phone\"\npublic_key = \"{key}\"\n\
                 principal = \"owner\"\npaired_at = \"{at}\"\npaired_on = \"tower\"\n\
                 updated_at = \"{at}\"\nupdated_on = \"tower\"\n\
                 name_updated_at = \"{at}\"\nname_updated_on = \"tower\"\n\
                 role_updated_at = \"{at}\"\nrole_updated_on = \"tower\"\n{flags}\
                 paired_by = {{ principal = \"owner\", device = \"{paired_by}\" }}\n\n\
                 [removed.{gone}]\nname = \"handset\"\nprincipal = \"owner\"\n\
                 removed_at = \"2026-11-24T10:05:00Z\"\nremoved_on = \"tower\"\n",
                gone = "ab".repeat(16),
            );
            fs::write(host.paths().config_file("devices.toml"), text).unwrap();
        };
        let get = || {
            let request = json!({"protocol": STREAM_PROTOCOL, "op": "get", "path": file});
            let mut out = Vec::new();
            serve_with_options(
                &host,
                Some("owner"),
                Door::Stream,
                None,
                StreamServeOptions {
                    pairing_id: Some(PAIRING.to_owned()),
                    ..StreamServeOptions::default()
                },
                Cursor::new(format!("{request}\n").into_bytes()),
                &mut out,
            )
        };
        let tunnel = || {
            let config = ConfigStore::new(host.paths().config_dir());
            authorise_tunnel_relay(
                &host,
                &config,
                Some("owner"),
                Door::Ssh,
                Some(PAIRING),
                None,
            )
        };

        let somebody_else = "cd".repeat(16);
        write_devices(&somebody_else, "");
        get().unwrap();
        tunnel().unwrap();
        for (why, paired_by, flags) in [
            ("quarantined", "ab".repeat(16), ""),
            (
                "conflicting immutable identity",
                somebody_else.clone(),
                "conflict = true\n",
            ),
            (
                "conflicting role updates",
                somebody_else,
                "role_conflict = true\n",
            ),
        ] {
            write_devices(&paired_by, flags);
            for error in [
                get().map(drop).expect_err(why),
                tunnel().map(drop).expect_err(why).1,
            ] {
                assert_eq!(error.code, ErrorCode::Denied, "{why}: {error:?}");
                assert!(error.message.contains(why), "{why}: {error:?}");
            }
        }
    }

    #[test]
    fn relayed_tunnel_admission_refuses_a_role_with_a_deny_rule_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let host = make_host(dir.path(), "tower", 22, &["127.0.0.1"]);
        let config = ConfigStore::new(host.paths().config_dir());
        let admit = |principal: &str| {
            let pairing = "0123456789abcdef0123456789abcdef";
            authorise_tunnel_relay(
                &host,
                &config,
                Some(principal),
                Door::Ssh,
                Some(pairing),
                None,
            )
        };
        assert_eq!(admit("minimal").unwrap(), "minimal");
        for (principal, role, helps) in [
            ("blocked", "nobody", "role other than nobody"),
            ("newer", "effect:future", "update legion"),
        ] {
            let (who, err) = admit(principal).unwrap_err();
            assert_eq!(who.as_deref(), Some(principal));
            assert_eq!(err.code, ErrorCode::Denied, "{err:?}");
            assert!(err.message.contains(role), "{err:?}");
            assert!(err.hint.as_deref().unwrap().contains(helps), "{err:?}");
        }
    }

    #[test]
    fn serve_tunnel_checks_auth_extra_fields_and_preserves_pipelined_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (port, echo_thread) = spawn_echo_server("127.0.0.1");
        let host = make_host(dir.path(), "studio", port, &["127.0.0.1"]);

        // 1. Extra destination field refused with `invalid_args`.
        let mut out = Vec::new();
        let req = format!(
            "{}\n",
            json!({"protocol": STREAM_PROTOCOL, "op": "tunnel", "as": "minimal", "host": "127.0.0.1"})
        );
        let err = serve_with_options(
            &host,
            None,
            Door::Stream,
            None,
            StreamServeOptions::default(),
            Cursor::new(req.into_bytes()),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgs);
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let caps = lines[0]["capabilities"].as_array().unwrap();
        assert!(caps.iter().any(|c| c == CAP_STREAM_TUNNEL));
        assert!(caps.iter().any(|c| c == CAP_STREAM_RELAY_TUNNEL));
        assert_eq!(lines[1]["error"]["code"], json!("invalid_args"));

        // 2. Non-delegating caller (`minimal` / `meta_only`) cannot open direct `op: "tunnel"`.
        let mut out = Vec::new();
        let req = format!(
            "{}\n",
            json!({"protocol": STREAM_PROTOCOL, "op": "tunnel", "as": "minimal"})
        );
        let err = serve_with_options(
            &host,
            Some("minimal"),
            Door::Stream,
            None,
            StreamServeOptions::default(),
            Cursor::new(req.into_bytes()),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("tunnel_requires_delegate"))
        );

        // 3. Paired device cannot open direct `op: "tunnel"` (even if pairing is valid).
        let pairing_id = "0123456789abcdef0123456789abcdef";
        let mut out = Vec::new();
        let req = format!("{}\n", json!({"protocol": STREAM_PROTOCOL, "op": "tunnel"}));
        let err = serve_with_options(
            &host,
            Some("minimal"),
            Door::Ssh,
            Some("handset"),
            StreamServeOptions {
                pairing_id: Some(pairing_id.to_owned()),
                ..StreamServeOptions::default()
            },
            Cursor::new(req.clone().into_bytes()),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("tunnel_requires_relay"))
        );

        // 4. HTTP door is always denied (even for delegating owner with `as`).
        let mut out = Vec::new();
        let req_as_minimal = format!(
            "{}\n",
            json!({"protocol": STREAM_PROTOCOL, "op": "tunnel", "as": "minimal"})
        );
        let err = serve_with_options(
            &host,
            None,
            Door::Http,
            None,
            StreamServeOptions::default(),
            Cursor::new(req_as_minimal.into_bytes()),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("tunnel_requires_pairing"))
        );

        // 5. Bare `op: "tunnel"` without `as` (plain owner shell) is denied.
        let mut out = Vec::new();
        let err = serve_with_options(
            &host,
            None,
            Door::Stream,
            None,
            StreamServeOptions::default(),
            Cursor::new(req.into_bytes()),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("tunnel_requires_relay"))
        );

        // 6. Delegating caller carrying a `nobody` principal in `as` is denied, and so is one
        //    whose role has a `deny` rule this version cannot read.
        for (blocked, helps) in [
            ("blocked", "role other than nobody"),
            ("newer", "update legion"),
        ] {
            let mut out = Vec::new();
            let req_blocked = format!(
                "{}\n",
                json!({"protocol": STREAM_PROTOCOL, "op": "tunnel", "as": blocked})
            );
            let err = serve_with_options(
                &host,
                None,
                Door::Stream,
                None,
                StreamServeOptions::default(),
                Cursor::new(req_blocked.into_bytes()),
                &mut out,
            )
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied, "{blocked}");
            assert!(err.hint.as_deref().unwrap().contains(helps), "{err:?}");
        }

        // 7. `op: "relay"` targeting self (`on == host.name()`) with `op: "tunnel"` is refused.
        let mut out = Vec::new();
        let req_self = format!(
            "{}\n",
            json!({
                "protocol": STREAM_PROTOCOL,
                "op": "relay",
                "on": "studio",
                "request": {"protocol": STREAM_PROTOCOL, "op": "tunnel"}
            })
        );
        let err = serve_with_options(
            &host,
            Some("minimal"),
            Door::Ssh,
            Some("handset"),
            StreamServeOptions {
                pairing_id: Some(pairing_id.to_owned()),
                ..StreamServeOptions::default()
            },
            Cursor::new(req_self.into_bytes()),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("tunnel_self"))
        );

        // 8. Delegating caller (`owner`) with non-`nobody` `as` principal (having NO `fs.*`
        //    permissions) succeeds and preserves bytes pipelined right after the header line.
        let mut pipelined = format!(
            "{}\n",
            json!({"protocol": STREAM_PROTOCOL, "op": "tunnel", "as": "minimal"})
        )
        .into_bytes();
        pipelined.extend_from_slice(b"SSH-2.0-pipelined-bytes\r\n");
        let mut out = Vec::new();
        serve_with_options(
            &host,
            None,
            Door::Stream,
            None,
            StreamServeOptions::default(),
            Cursor::new(pipelined),
            &mut out,
        )
        .unwrap();
        let mut reader = BufReader::new(Cursor::new(out));
        let mut greeting = String::new();
        reader.read_line(&mut greeting).unwrap();
        let mut ready = String::new();
        reader.read_line(&mut ready).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&ready).unwrap(),
            json!({"tunnel": true})
        );
        let mut echoed = Vec::new();
        reader.read_to_end(&mut echoed).unwrap();
        assert_eq!(echoed, b"SSH-2.0-pipelined-bytes\r\n");
        echo_thread.join().unwrap();
    }

    #[test]
    fn tunnel_dials_only_addresses_this_machine_holds() {
        let v4 = |text: &str| IpAddr::V4(text.parse::<Ipv4Addr>().unwrap());
        let v6 = |text: &str| IpAddr::V6(text.parse::<Ipv6Addr>().unwrap());
        let held = |text: &str, prefix: u8| InterfaceAddr {
            addr: text.parse().unwrap(),
            prefix,
        };
        let assigned = [
            held("127.0.0.1", 8),
            held("::1", 128),
            held("192.0.2.10", 24),
            held("2001:db8::10", 64),
            held("::ffff:198.51.100.20", 120),
        ];

        // Held addresses are dialled.
        for ip in ["127.0.0.1", "::1", "192.0.2.10", "2001:db8::10"] {
            let ip: IpAddr = ip.parse().unwrap();
            assert_eq!(tunnel_dial_ip(ip, &assigned), Some(ip), "{ip}");
        }
        // A list entry in mapped form counts as the IPv4 address it carries.
        assert_eq!(
            tunnel_dial_ip(v4("198.51.100.20"), &assigned),
            Some(v4("198.51.100.20"))
        );

        // Other addresses on a held network belong to other machines, except on loopback, where
        // this machine answers the whole listed network.
        assert_eq!(tunnel_dial_ip(v4("192.0.2.11"), &assigned), None);
        assert_eq!(tunnel_dial_ip(v6("2001:db8::11"), &assigned), None);
        assert_eq!(tunnel_dial_ip(v4("198.51.100.21"), &assigned), None);
        assert_eq!(
            tunnel_dial_ip(v4("127.0.0.2"), &assigned),
            Some(v4("127.0.0.2"))
        );
        assert_eq!(
            tunnel_dial_ip(v4("127.0.0.2"), &[held("127.0.0.1", 32)]),
            None
        );
        // A loopback entry in mapped form states its prefix over all 128 bits: `/104` is the
        // IPv4 `/8`, `/128` the address alone.
        assert_eq!(
            tunnel_dial_ip(v4("127.0.0.2"), &[held("::ffff:127.0.0.1", 104)]),
            Some(v4("127.0.0.2"))
        );
        assert_eq!(
            tunnel_dial_ip(v4("127.0.0.2"), &[held("::ffff:127.0.0.1", 128)]),
            None
        );
        // Without a list nothing is dialled, loopback included.
        assert_eq!(tunnel_dial_ip(v4("127.0.0.1"), &[]), None);

        // IPv4-mapped IPv6 is read as its IPv4 address, then judged and dialled as that.
        assert_eq!(
            tunnel_dial_ip(v6("::ffff:192.0.2.10"), &assigned),
            Some(v4("192.0.2.10"))
        );
        assert_eq!(
            tunnel_dial_ip(v6("::ffff:127.0.0.1"), &assigned),
            Some(v4("127.0.0.1"))
        );
        assert_eq!(tunnel_dial_ip(v6("::ffff:192.0.2.11"), &assigned), None);

        // Refused outright, even when the list claims them.
        let claimed = [
            held("0.0.0.0", 0),
            held("::", 0),
            held("224.0.0.1", 32),
            held("ff02::1", 128),
            held("255.255.255.255", 32),
            held("::192.0.2.10", 128),
            held("::127.0.0.1", 128),
        ];
        for entry in claimed {
            assert_eq!(tunnel_dial_ip(entry.addr, &claimed), None, "{entry:?}");
        }
        for ip in [
            "::ffff:0.0.0.0",
            "::ffff:255.255.255.255",
            "::ffff:224.0.0.1",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert_eq!(tunnel_dial_ip(ip, &assigned), None, "{ip}");
        }
        // IPv4-compatible IPv6 is not read as its IPv4 address either.
        assert_eq!(tunnel_dial_ip(v6("::192.0.2.10"), &assigned), None);
        assert_eq!(tunnel_dial_ip(v6("::127.0.0.1"), &assigned), None);
        // A subnet's broadcast address is not an interface address.
        assert_eq!(tunnel_dial_ip(v4("192.0.2.255"), &assigned), None);
    }

    /// Whether something listens on `ip` and `port`. A listener on this machine is reached at once,
    /// while Windows takes two seconds to report a refusal, so this does not wait for one.
    fn answers(ip: &str, port: u16) -> bool {
        let addr = SocketAddr::new(ip.parse().unwrap(), port);
        StdTcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
    }

    /// The addresses a tunnel tries when every one refuses, and the error it ends with.
    async fn refused_dials(hosts: &[&str], assigned: Vec<InterfaceAddr>) -> (Vec<String>, String) {
        let dir = tempfile::tempdir().unwrap();
        let host = make_host(dir.path(), "studio", 22, hosts);
        let config = Arc::new(ConfigStore::new(host.paths().config_dir()));
        let options = StreamServeOptions::default();
        let auth_check = RelayAuthCheck::new(
            &host,
            Arc::clone(&config),
            ActsAs::new(None, Some("minimal"), "minimal"),
            &options,
            RelayAuthTarget::Tunnel,
        );
        let dialled = std::cell::RefCell::new(Vec::new());
        let err = connect_self_sshd_with(
            &host,
            &config,
            &options,
            &auth_check,
            || assigned,
            async |addr: SocketAddr| {
                dialled.borrow_mut().push(addr.to_string());
                Err(std::io::ErrorKind::ConnectionRefused.into())
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!(REASON_OWN_SSHD_UNREACHABLE))
        );
        (dialled.into_inner(), err.message)
    }

    #[tokio::test]
    async fn a_tunnel_dials_loopback_and_then_only_addresses_of_this_machine() {
        let held = |prefix| {
            vec![InterfaceAddr {
                addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
                prefix,
            }]
        };

        // An advertised address no interface holds is reported and never dialled.
        for (hosts, assigned) in [
            (["127.0.0.2"], held(32)),
            (["192.0.2.1"], legion_os::net_addr::assigned_addresses()),
        ] {
            let (dialled, message) = refused_dials(&hosts, assigned).await;
            assert_eq!(dialled, ["127.0.0.1:22", "[::1]:22"], "{hosts:?}");
            assert!(message.contains("not a local address"), "{message}");
        }

        // One that this machine holds is dialled after both loopback addresses.
        let (dialled, message) = refused_dials(&["127.0.0.2"], held(8)).await;
        assert_eq!(dialled, ["127.0.0.1:22", "[::1]:22", "127.0.0.2:22"]);
        assert!(!message.contains("not a local address"), "{message}");
    }

    /// Asks for a tunnel, sends `bytes` through it and returns what came back.
    fn echoed_through_tunnel(host: &Host, bytes: &[u8]) -> Vec<u8> {
        let mut req = format!(
            "{}\n",
            json!({"protocol": STREAM_PROTOCOL, "op": "tunnel", "as": "minimal"})
        )
        .into_bytes();
        req.extend_from_slice(bytes);
        let mut out = Vec::new();
        serve_with_options(
            host,
            None,
            Door::Stream,
            None,
            StreamServeOptions::default(),
            Cursor::new(req),
            &mut out,
        )
        .unwrap();
        let mut reader = BufReader::new(Cursor::new(out));
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"tunnel": true})
        );
        let mut echoed = Vec::new();
        reader.read_to_end(&mut echoed).unwrap();
        echoed
    }

    // The next three meet real refusals, two seconds each on Windows, so each is a test of its own.

    #[test]
    fn a_tunnel_reaches_an_sshd_that_listens_only_on_ipv6_loopback() {
        let Ok(listener) = TcpListener::bind(("::1", 0)) else {
            return;
        };
        let port = listener.local_addr().unwrap().port();
        if answers("127.0.0.1", port) {
            return;
        }
        let echo_thread = echo_once(listener);
        let dir = tempfile::tempdir().unwrap();
        let host = make_host(dir.path(), "studio", port, &[]);
        assert_eq!(
            echoed_through_tunnel(&host, b"via-ipv6-loopback"),
            b"via-ipv6-loopback"
        );
        echo_thread.join().unwrap();
    }

    #[test]
    fn a_tunnel_reaches_an_sshd_that_listens_only_on_an_advertised_local_address() {
        // macOS has no 127.0.0.2 unless somebody adds it.
        let Ok(listener) = TcpListener::bind(("127.0.0.2", 0)) else {
            return;
        };
        let port = listener.local_addr().unwrap().port();
        if answers("127.0.0.1", port) || answers("::1", port) {
            return;
        }
        let echo_thread = echo_once(listener);
        let dir = tempfile::tempdir().unwrap();
        let host = make_host(dir.path(), "studio", port, &["127.0.0.2"]);
        assert_eq!(
            echoed_through_tunnel(&host, b"via-fallback"),
            b"via-fallback"
        );
        echo_thread.join().unwrap();
    }

    #[test]
    fn a_tunnel_to_an_sshd_that_does_not_run_ends_in_one_unreachable_error() {
        let unused = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = unused.local_addr().unwrap().port();
        drop(unused);
        let dir = tempfile::tempdir().unwrap();
        let host = make_host(dir.path(), "studio", port, &["192.0.2.1"]);
        let mut out = Vec::new();
        let err = serve_with_options(
            &host,
            None,
            Door::Stream,
            None,
            StreamServeOptions::default(),
            Cursor::new(
                format!(
                    "{}\n",
                    json!({"protocol": STREAM_PROTOCOL, "op": "tunnel", "as": "minimal"})
                )
                .into_bytes(),
            ),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!(REASON_OWN_SSHD_UNREACHABLE))
        );
        assert!(err.message.contains("not a local address"), "{err}");
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[1]["error"]["code"], json!("unreachable"));
        assert_eq!(
            lines[1]["error"]["details"]["reason"],
            json!(REASON_OWN_SSHD_UNREACHABLE)
        );
    }

    #[test]
    fn serve_tunnel_survives_idle_timeouts_and_cuts_on_live_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let (port, _echo_thread) = spawn_echo_server("127.0.0.1");
        let host = make_host(dir.path(), "studio", port, &["127.0.0.1"]);

        let (mut client_w, server_r) = tcp_pair();
        let client_r = client_w.try_clone().unwrap();
        let server_w = server_r.try_clone().unwrap();
        let host_bg = host.clone();
        let serve_thread = thread::spawn(move || {
            serve_with_options(
                &host_bg,
                None,
                Door::Stream,
                None,
                StreamServeOptions {
                    keep_open_idle_timeout: Duration::from_millis(60),
                    downstream_read_timeout: Duration::from_millis(60),
                    ..StreamServeOptions::default()
                },
                server_r,
                server_w,
            )
        });

        let mut reader = BufReader::new(client_r);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        writeln!(
            client_w,
            "{}",
            json!({"protocol": STREAM_PROTOCOL, "op": "tunnel", "as": "minimal"})
        )
        .unwrap();
        client_w.flush().unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"tunnel": true})
        );

        // Stay completely idle well past both 60 ms timeouts: tunnel must stay open!
        thread::sleep(Duration::from_millis(250));
        client_w.write_all(b"after-idle").unwrap();
        client_w.flush().unwrap();
        let mut got = [0u8; 10];
        reader.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"after-idle");

        // Now demote `minimal` to `nobody` while completely idle: watchdog must cut the tunnel.
        fs::write(
            host.paths().config_file("policy.toml"),
            "default = \"owner\"\n\n[principals.minimal]\nrole = \"nobody\"\n",
        )
        .unwrap();
        // Six seconds, but counted in waits: a busy machine delays them and the watchdog alike.
        let cut = (0..120).any(|_| {
            thread::sleep(Duration::from_millis(50));
            serve_thread.is_finished()
        });
        assert!(cut, "the tunnel outlived its grant");
        let outcome = serve_thread.join().unwrap();
        let err = outcome.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
    }
}

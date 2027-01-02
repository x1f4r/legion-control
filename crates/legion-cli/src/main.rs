//! `legion`: one binary on every machine, giving people and agents the same tools.
//!
//! Exit codes: 0 when the call succeeded, 1 when it failed (the error object is on stdout as JSON
//! unless stdout is a terminal, where a readable message goes to stderr instead), 2 when the
//! command line itself is wrong.

mod args;
mod cp;
mod pair;
mod render;
mod rpc;
mod serve;
mod verb;

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use legion_core::proto::{ErrorBody, ErrorCode, Target, ToolList};
use legion_core::{
    CANCEL_GRACE, Call, CancellationToken, Door, EventSink, Node, Paths, RouteOutcome, Router,
    VERSION, format_version_line,
};
use legion_doors::mcp::{self, McpDoor};
use legion_net::stream::Host;
use legion_net::{Fleet, Subcommand};
use legion_tools::device::enrol::EnrolReply;
use legion_wire::PeerKey;
use serde::Serialize;
use serde_json::Value;
use tokio::io::AsyncReadExt;

use crate::args::{
    ArgsSource, CallCommand, Command, GateCommand, GateHome, USAGE, UsageError, command_help,
};

const FAILED: u8 = 1;
const USAGE_ERROR: u8 = 2;
/// Bounded wait for a cancelled call to stop and audit after a termination signal.
const SHUTDOWN_GRACE: Duration = CANCEL_GRACE.saturating_add(Duration::from_secs(4));

#[global_allocator]
static ALLOCATOR: legion_os::capped_alloc::CappedAlloc =
    legion_os::capped_alloc::CappedAlloc::new();

fn main() -> ExitCode {
    legion_core::record_current_exe();
    legion_core::record_build(option_env!("LEGION_BUILD_ID"));
    // First, so that a holder, of which there is one for each open terminal, costs little.
    let words: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(code) = legion_term::holder::try_hold_cli(&words) {
        return code;
    }
    if let Some(code) = legion_tools::job::try_supervise_cli(std::env::args_os().skip(1)) {
        return code;
    }
    if let Some(code) = legion_net::transfer::try_supervise_cli(std::env::args_os().skip(1)) {
        return code;
    }
    if let Some(code) = legion_tools::power::try_delay_cli(std::env::args_os().skip(1)) {
        return code;
    }
    if let Some(code) = legion_tools::fs::try_thumb_worker_cli(std::env::args_os().skip(1)) {
        return code;
    }
    legion_tools::fs::enable_thumb_worker_self();
    legion_tools::update::cleanup_old_binary();
    let command = match args::parse(std::env::args_os().skip(1)) {
        Ok(command) => command,
        Err(error) => return usage_error(&error),
    };
    match command {
        Command::Version => {
            out(&format!(
                "{}\n",
                format_version_line(VERSION, legion_core::build())
            ));
            ExitCode::SUCCESS
        }
        Command::Help { tool: None, .. } => {
            out(&format!("{USAGE}\n"));
            ExitCode::SUCCESS
        }
        Command::Help {
            tool: Some(name), ..
        } if command_help(&name).is_some() => {
            out(&format!("{}\n", command_help(&name).unwrap_or_default()));
            ExitCode::SUCCESS
        }
        command => match runtime_for(&command).enable_all().build() {
            Ok(runtime) => {
                let code = runtime.block_on(run(command));
                // A read of stdin cannot be cancelled, and would keep the runtime from shutting
                // down until the input ends; nothing else is left running by now.
                runtime.shutdown_background();
                code
            }
            Err(error) => {
                err(&format!(
                    "legion: the async runtime could not start: {error}\n"
                ));
                ExitCode::from(FAILED)
            }
        },
    }
}

fn runtime_for(command: &Command) -> tokio::runtime::Builder {
    let one_thread = match command {
        Command::Help { .. } | Command::Tools { .. } => true,
        // The guard does everything on the thread it is called on.
        Command::Verb { name, .. } => name == "guard",
        _ => false,
    };
    if one_thread {
        return tokio::runtime::Builder::new_current_thread();
    }
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    // Each pipe or forced command serves a single session. Leave room for concurrent
    // calls and cancellation without starting one worker per CPU for every connection.
    if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
        match command {
            Command::Call(CallCommand { on: None, .. }) => {
                builder.worker_threads(2);
            }
            Command::Stream { .. }
            | Command::Rpc { .. }
            | Command::Gate(GateCommand::As { .. }) => {
                let cpus = std::thread::available_parallelism().map_or(2, usize::from);
                builder.worker_threads(cpus.min(4));
            }
            _ => {}
        }
    }
    builder
}

async fn run(command: Command) -> ExitCode {
    let command = match command {
        Command::Verb { name, args } => return run_verb(&name, args).await,
        command => command,
    };
    let json = match &command {
        Command::Call(call) => call.json,
        Command::Cp(cp) => cp.json,
        Command::Pair(pair) => pair.json,
        Command::Tools { json, .. } | Command::Help { json, .. } => *json,
        _ => false,
    };
    let paths_result = match &command {
        Command::Gate(GateCommand::As { home, .. } | GateCommand::Enrol { home, .. }) => {
            let resolved = match home {
                GateHome::Root(root) => Paths::from_explicit_home(root),
                GateHome::Split {
                    config_dir,
                    state_dir,
                } => Paths::from_explicit_dirs(config_dir, state_dir),
                GateHome::Default => Paths::from_gate_default(),
            };
            resolved.and_then(|paths| {
                // When a forced command pins a Legion home (`--home` or `--config-dir`/`--state-dir`),
                // refuse immediately if its config directory or `node.toml` no longer exists —
                // before `Node::new` can create any directories on disk.
                if !matches!(home, GateHome::Default) {
                    let cfg_dir = paths.config_dir();
                    let node_toml = paths.config_file("node.toml");
                    if !cfg_dir.is_dir() || !node_toml.is_file() {
                        return Err(ErrorBody::new(
                            ErrorCode::Failed,
                            format!(
                                "Pinned Legion home {} is missing its configuration ({}).",
                                cfg_dir.display(),
                                node_toml.display(),
                            ),
                        )
                        .with_hint(
                            "Restore that Legion home or remove this orphaned key with `legion device.remove name=<device> foreign=true`.",
                        ));
                    }
                }
                Ok(paths)
            })
        }
        _ => Paths::from_env(),
    };
    let (node, fleet, router) = match paths_result {
        Ok(paths) => {
            legion_net::updates::cleanup_stale_staging(&paths);
            let fleet = Fleet::new(&paths);
            let mut registry = legion_tools::registry();
            legion_net::register(&mut registry, fleet.clone());
            let router = Arc::new(fleet.clone()) as Arc<dyn Router>;
            (Node::new(paths, registry), fleet, router)
        }
        // The stdout of `legion rpc`, `legion mcp`, `legion stream` and `legion gate` carries
        // protocol messages and nothing else; stream and gate --enrol report startup errors as
        // their one JSON reply line.
        Err(error)
            if matches!(
                command,
                Command::Rpc { .. }
                    | Command::Mcp { .. }
                    | Command::Stream { .. }
                    | Command::Gate(_)
            ) =>
        {
            match command {
                Command::Stream { .. } => {
                    out(&format!("{}\n", serde_json::json!({ "error": error })));
                }
                Command::Gate(GateCommand::Enrol { .. }) => {
                    let reply = EnrolReply::from_error(error.clone());
                    if let Ok(line) = serde_json::to_string(&reply) {
                        out(&format!("{line}\n"));
                    }
                }
                _ => {}
            }
            err(&render::error(&error));
            return ExitCode::from(FAILED);
        }
        Err(error) => return failed(&error, json),
    };
    match command {
        Command::Call(call) => {
            let shutdown = install_shutdown_token();
            // At a terminal, asking for a change goes on into signing it, so that adding a machine is
            // one command.
            let asking = (verb::sign::asks(&call.tool)
                && !call.json
                && io::stdin().is_terminal()
                && io::stdout().is_terminal())
            .then(|| call.tool.clone());
            let (code, reply) = call_tool(&node, router.as_ref(), call, shutdown).await;
            router.shutdown().await;
            match (asking, reply) {
                (Some(tool), Some(reply)) => verb::sign::follow(&tool, &reply, node.paths()).await,
                _ => code,
            }
        }
        Command::Tools { json, filter } => {
            let mut tools = node.tool_specs();
            tools.retain(|spec| filter.matches(spec));
            if wants_json(json) {
                print_json(&ToolList::from(tools), json);
            } else {
                out(&render::tools(&tools));
            }
            ExitCode::SUCCESS
        }
        Command::Help {
            tool: Some(tool),
            json,
        } => match node.spec(&tool) {
            Ok(spec) if wants_json(json) => {
                print_json(&spec, json);
                ExitCode::SUCCESS
            }
            Ok(spec) => {
                out(&render::help(&spec));
                ExitCode::SUCCESS
            }
            Err(error) => failed(&error, json),
        },
        Command::Cp(command) => {
            let shutdown = install_shutdown_token();
            let code = cp::run(&node, router.as_ref(), command, shutdown).await;
            router.shutdown().await;
            code
        }
        Command::Rpc { pinned } => {
            if let Ok(node_file) = node.config().get::<legion_core::config::NodeFile>() {
                legion_tools::device::registry::repair_incomplete_enrolments_at_start(
                    node.paths(),
                    &node.name(),
                    &node_file,
                );
            }
            legion_tools::fav_identity::spawn_startup_refresh(&node);
            let shutdown = install_shutdown_token();
            let nobody = Vec::new();
            serve_rpc(
                node,
                router,
                pinned,
                Door::Rpc,
                None,
                None,
                nobody,
                shutdown,
            )
            .await
        }
        Command::Mcp { pinned, compact } => {
            if let Ok(node_file) = node.config().get::<legion_core::config::NodeFile>() {
                legion_tools::device::registry::repair_incomplete_enrolments_at_start(
                    node.paths(),
                    &node.name(),
                    &node_file,
                );
            }
            legion_tools::fav_identity::spawn_startup_refresh(&node);
            let shutdown = install_shutdown_token();
            serve_mcp(node, router, pinned, compact, shutdown).await
        }
        Command::Stream { pinned } => {
            let shutdown = install_shutdown_token();
            let code = serve_stream(&node, fleet, pinned, Door::Stream, None, None, shutdown).await;
            router.shutdown().await;
            code
        }
        Command::Gate(GateCommand::As {
            pinned,
            device,
            pairing,
            account,
            ..
        }) => {
            if let Ok(node_file) = node.config().get::<legion_core::config::NodeFile>() {
                legion_tools::device::registry::repair_incomplete_enrolments_at_start(
                    node.paths(),
                    &node.name(),
                    &node_file,
                );
            }
            legion_tools::fav_identity::spawn_startup_refresh(&node);
            let shutdown = install_shutdown_token();
            gate(
                node, fleet, router, pinned, device, pairing, account, shutdown,
            )
            .await
        }
        Command::Gate(GateCommand::Enrol { id, account, .. }) => {
            let shutdown = install_shutdown_token();
            enrol(node, router, id, account, shutdown).await
        }
        Command::Pair(command) => {
            let shutdown = install_shutdown_token();
            let code = pair::run(&node, router.as_ref(), command, shutdown).await;
            router.shutdown().await;
            code
        }
        Command::Serve { listen, help } => {
            if let Ok(node_file) = node.config().get::<legion_core::config::NodeFile>() {
                legion_tools::device::registry::repair_incomplete_enrolments_at_start(
                    node.paths(),
                    &node.name(),
                    &node_file,
                );
            }
            legion_tools::fav_identity::spawn_startup_refresh(&node);
            let shutdown = install_shutdown_token();
            serve::run(node, router, listen, help, shutdown).await
        }
        Command::Help { tool: None, .. } | Command::Version | Command::Verb { .. } => {
            out(&format!("{USAGE}\n"));
            ExitCode::SUCCESS
        }
    }
}

/// A command of [`args::VERBS`]. It makes for itself what it needs of a node, and none of them needs
/// all of it.
async fn run_verb(name: &str, args: Vec<String>) -> ExitCode {
    let Some(verb) = args::verb(name) else {
        return usage_error(&UsageError(format!("{name} is not a command.")));
    };
    match Paths::from_env() {
        Ok(paths) => (verb.run)(args, paths).await,
        Err(error) => {
            err(&render::error(&error));
            ExitCode::from(FAILED)
        }
    }
}

/// `legion rpc`: JSON-RPC on stdin and stdout until stdin ends or a termination signal fires. Only the
/// first is a success: whoever reads the exit code learns from it whether every request that came in
/// was taken, and a signal can come between two of them.
#[allow(clippy::too_many_arguments)]
async fn serve_rpc(
    node: Node,
    router: Arc<dyn Router>,
    pinned: Option<String>,
    door: Door,
    device: Option<String>,
    pairing_id: Option<String>,
    carried: Vec<PeerKey>,
    shutdown: CancellationToken,
) -> ExitCode {
    let signalled = shutdown.clone();
    match rpc::serve_until(
        tokio::io::stdin(),
        tokio::io::stdout(),
        node,
        router,
        pinned,
        door,
        device,
        pairing_id,
        carried,
        shutdown,
    )
    .await
    {
        Ok(()) if signalled.is_cancelled() => ExitCode::from(FAILED),
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            err(&format!("legion rpc: the session ended: {error}\n"));
            ExitCode::from(FAILED)
        }
    }
}

/// A time that a test sets for a debug build. A program that ships never looks.
fn test_time(name: &str) -> Option<Duration> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let ms = std::env::var(name).ok()?.trim().parse().ok()?;
    (ms > 0).then(|| Duration::from_millis(ms))
}

/// `legion stream`: one bulk-data operation on stdin and stdout. Its reason for failing, when it
/// fails, goes to stderr whether or not it could still be said on stdout.
async fn serve_stream(
    node: &Node,
    fleet: Fleet,
    pinned: Option<String>,
    door: Door,
    device: Option<String>,
    pairing_id: Option<String>,
    shutdown: CancellationToken,
) -> ExitCode {
    let host = Host::new(node.paths().clone(), node.name()).with_node(node.clone());
    let client_gone = CancellationToken::new();
    let watch_stop = CancellationToken::new();
    let client_watcher = if legion_os::pipe::stdout_is_peer_stream() {
        let gone_tok = client_gone.clone();
        let stop_tok = watch_stop.clone();
        let shut_tok = shutdown.clone();
        Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(100));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    () = stop_tok.cancelled() => break,
                    () = shut_tok.cancelled() => break,
                    _ = interval.tick() => {
                        if legion_os::pipe::stdout_peer_closed() {
                            gone_tok.cancel();
                            break;
                        }
                    }
                }
            }
        }))
    } else {
        None
    };

    let revoke_abort = CancellationToken::new();
    let downstream_read_timeout = test_time("LEGION_TEST_RELAY_TIMEOUT_MS")
        .unwrap_or(legion_net::stream::DEFAULT_RELAY_READ_TIMEOUT);
    let revocation_reply_time = test_time("LEGION_TEST_REVOCATION_REPLY_MS")
        .unwrap_or(legion_net::stream::REVOCATION_REPLY_TIME);
    let most_busy = test_time("LEGION_TEST_RELAY_MOST_BUSY_MS")
        .unwrap_or(legion_net::stream::StreamServeOptions::default().most_busy);
    // Keep the normal startup budget when shortening inactivity checks for tests.
    #[cfg(debug_assertions)]
    let host = host.with_relay_startup_timeout(legion_net::stream::DEFAULT_RELAY_READ_TIMEOUT);
    let stream_options = legion_net::stream::StreamServeOptions {
        pairing_id,
        abort_on_revoke: Some(revoke_abort.clone()),
        shutdown: Some(shutdown.clone()),
        client_gone: Some(client_gone),
        downstream_read_timeout,
        most_busy,
        fleet: Some(fleet),
        runtime: Some(tokio::runtime::Handle::current()),
        ..legion_net::stream::StreamServeOptions::default()
    };

    let mut served = tokio::task::spawn_blocking(move || {
        legion_net::stream::serve_with_options(
            &host,
            pinned.as_deref(),
            door,
            device.as_deref(),
            stream_options,
            io::stdin(),
            io::stdout().lock(),
        )
    });
    let outcome = tokio::select! {
        result = &mut served => Some(result),
        () = revoke_abort.cancelled() => {
            tokio::time::timeout(revocation_reply_time, served)
                .await
                .ok()
        }
        () = shutdown.cancelled() => {
            // Give an operation that is already finishing a short window to tear down downstream
            // processes and audit cleanly without hanging if stdin stays open.
            tokio::time::timeout(Duration::from_millis(750), served)
                .await
                .ok()
        }
    };
    watch_stop.cancel();
    if let Some(watcher) = client_watcher {
        watcher.abort();
    }
    match outcome {
        Some(Ok(Ok(()))) => ExitCode::SUCCESS,
        Some(Ok(Err(error))) => {
            err(&format!("legion stream: {}\n", error.message));
            ExitCode::from(FAILED)
        }
        Some(Err(error)) => {
            err(&format!("legion stream: the operation stopped: {error}\n"));
            ExitCode::from(FAILED)
        }
        None => {
            if revoke_abort.is_cancelled() {
                err("legion stream: permissions or device access were revoked mid-stream\n");
            } else {
                err("legion stream: stopped by signal\n");
            }
            ExitCode::from(FAILED)
        }
    }
}

/// `legion gate`: serves what a key forced to it asked for, when that is exactly `legion rpc` or
/// `legion stream` as the ssh connector sends them, pinned to the key's principal. The request is
/// only compared, never run. When `--device` is passed (as on paired-device keys), registers the
/// live process under `state/device-sessions/` so `device.remove` ends it immediately. When
/// `--account` is passed (on Windows's shared `administrators_authorized_keys`), refuses any other
/// OS account.
#[allow(clippy::too_many_arguments)]
async fn gate(
    node: Node,
    fleet: Fleet,
    router: Arc<dyn Router>,
    pinned: String,
    device: Option<String>,
    pairing: Option<String>,
    account: Option<String>,
    shutdown: CancellationToken,
) -> ExitCode {
    if let Err(error) = legion_tools::device::authkeys::verify_gate_account(account.as_deref()) {
        router.shutdown().await;
        err(&format!("legion gate: {}\n", error.message));
        return ExitCode::from(FAILED);
    }
    let requested = std::env::var("SSH_ORIGINAL_COMMAND")
        .ok()
        .and_then(|command| legion_net::gate::requested(&command));
    let Some(subcommand) = requested else {
        router.shutdown().await;
        err(&format!("{}\n", legion_net::gate::REFUSAL));
        return ExitCode::from(FAILED);
    };
    let mut session = if let Some(device_name) = device.as_deref() {
        match legion_tools::device::sessions::DeviceSessionGuard::register(
            node.paths(),
            device_name,
            pairing.as_deref(),
            &pinned,
        ) {
            Ok(guard) => Some(guard),
            Err(error) => {
                router.shutdown().await;
                err(&render::error(&error));
                return ExitCode::from(FAILED);
            }
        }
    } else {
        None
    };
    if let (Some(device_name), Some(pairing_id)) = (device.as_deref(), pairing.as_deref()) {
        let auth_check = node
            .config()
            .get::<legion_core::config::NodeFile>()
            .and_then(|node_file| {
                legion_tools::device::registry::verify_gate_device(
                    node.paths(),
                    &node.name(),
                    &node_file,
                    device_name,
                    pairing_id,
                    &pinned,
                    account.as_deref(),
                )
            });
        match auth_check {
            Ok(removed_stale) => {
                let own_stale = removed_stale
                    .iter()
                    .any(|t| t.pairing_id.as_deref() == Some(pairing_id));
                for stale_target in &removed_stale {
                    let is_self = stale_target.pairing_id.as_deref() == Some(pairing_id);
                    if !is_self {
                        let _ =
                            legion_tools::device::sessions::terminate_device_sessions_for_target(
                                node.paths(),
                                stale_target,
                                legion_tools::device::sessions::DEFAULT_TERMINATE_GRACE,
                            )
                            .await;
                    }
                }
                if own_stale {
                    err(&format!(
                        "legion gate: Device {device_name} ({pairing_id}) had a stale authorized_keys entry and is no longer authorized on this session.\n"
                    ));
                    router.shutdown().await;
                    if let Some(guard) = session.take() {
                        guard.reject_and_terminate_parent().await;
                    }
                    return ExitCode::from(FAILED);
                }
            }
            Err(error) => {
                err(&format!("legion gate: {}\n", error.message));
                router.shutdown().await;
                if error.code == ErrorCode::Denied
                    && let Some(guard) = session.take()
                {
                    guard.reject_and_terminate_parent().await;
                }
                return ExitCode::from(FAILED);
            }
        }
    }
    let _session = session;
    match subcommand {
        Subcommand::Rpc => {
            let phone = phone(&node, pairing.as_deref()).into_iter().collect();
            serve_rpc(
                node,
                router,
                Some(pinned),
                Door::Ssh,
                device,
                pairing,
                phone,
                shutdown,
            )
            .await
        }
        Subcommand::Stream => {
            let code = serve_stream(
                &node,
                fleet,
                Some(pinned),
                Door::Ssh,
                device,
                pairing,
                shutdown,
            )
            .await;
            router.shutdown().await;
            code
        }
    }
}

/// The id of the phone with this pairing, which whatever it makes is written down with. A phone that
/// comes by ssh has the same one as over the mesh, so that what it made can be found if it is stolen.
fn phone(node: &Node, pairing: Option<&str>) -> Option<PeerKey> {
    let devices = legion_tools::device::registry::load_devices_raw(node.paths()).ok()??;
    legion_wire::peers::device_id(&devices.devices.get(pairing?)?.public_key)
}

/// `legion gate --enrol <id>`: single-use enrolment forced command for a temporary invite key.
/// Ignores `SSH_ORIGINAL_COMMAND` completely, reads one JSON line from stdin, and writes one JSON
/// reply line on stdout.
async fn enrol(
    node: Node,
    router: Arc<dyn Router>,
    id: String,
    account: Option<String>,
    shutdown: CancellationToken,
) -> ExitCode {
    if let Err(error) = legion_tools::device::authkeys::verify_gate_account(account.as_deref()) {
        router.shutdown().await;
        let reply = EnrolReply::from_error(error);
        if let Ok(line) = serde_json::to_string(&reply) {
            out(&format!("{line}\n"));
        }
        return ExitCode::from(FAILED);
    }
    let result = legion_tools::device::enrol::run_enrol_io(
        &node,
        &id,
        tokio::io::stdin(),
        tokio::io::stdout(),
        shutdown.cancelled(),
    )
    .await;
    router.shutdown().await;
    if result.reply.is_ok() && result.delivered {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(FAILED)
    }
}

/// `legion mcp`: the node's tools for an AI agent, over MCP on stdin and stdout until stdin ends.
async fn serve_mcp(
    node: Node,
    router: Arc<dyn Router>,
    pinned: Option<String>,
    compact: bool,
    shutdown: CancellationToken,
) -> ExitCode {
    let door = match McpDoor::new(node, router, mcp::Options { pinned, compact }) {
        Ok(door) => door,
        Err(error) => {
            err(&render::error(&error));
            return ExitCode::from(FAILED);
        }
    };
    match door
        .serve_until(tokio::io::stdin(), tokio::io::stdout(), shutdown)
        .await
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            err(&format!("legion mcp: the session ended: {error}\n"));
            ExitCode::from(FAILED)
        }
    }
}

/// Installs OS termination-signal handlers synchronously on the runtime and returns a token that
/// cancels on SIGINT, SIGTERM or SIGHUP on Unix, and Ctrl-C, Ctrl-Break, Ctrl-Close or
/// Ctrl-Shutdown on Windows.
fn install_shutdown_token() -> CancellationToken {
    let token = CancellationToken::new();
    let fire = token.clone();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{Signal, SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok();
        let mut hup = signal(SignalKind::hangup()).ok();
        async fn recv(sig: Option<&mut Signal>) {
            match sig {
                Some(sig) => {
                    let _ = sig.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        }
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                () = recv(term.as_mut()) => {}
                () = recv(hup.as_mut()) => {}
            }
            fire.cancel();
        });
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
        let mut brk = ctrl_break().ok();
        let mut close = ctrl_close().ok();
        let mut down = ctrl_shutdown().ok();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                () = async {
                    match brk.as_mut() {
                        Some(sig) => {
                            let _ = sig.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                () = async {
                    match close.as_mut() {
                        Some(sig) => {
                            let _ = sig.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                () = async {
                    match down.as_mut() {
                        Some(sig) => {
                            let _ = sig.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
            fire.cancel();
        });
    }
    #[cfg(not(any(unix, windows)))]
    {
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            fire.cancel();
        });
    }
    token
}

/// Calls a tool and prints what came of it. Also gives the result itself, if it is that of one
/// machine and no error.
async fn call_tool(
    node: &Node,
    router: &dyn Router,
    command: CallCommand,
    shutdown: CancellationToken,
) -> (ExitCode, Option<Value>) {
    let args = match command.args {
        ArgsSource::Pairs(pairs) => Value::Object(pairs),
        ArgsSource::Json(text) => match args::json_object(&text, "--args") {
            Ok(args) => args,
            Err(error) => return (usage_error(&error), None),
        },
        ArgsSource::Stdin => {
            let mut text = String::new();
            if let Err(error) = tokio::io::stdin().read_to_string(&mut text).await {
                let error = UsageError(format!("--args -: stdin cannot be read: {error}."));
                return (usage_error(&error), None);
            }
            match args::json_object(&text, "The JSON on stdin") {
                Ok(args) => args,
                Err(error) => return (usage_error(&error), None),
            }
        }
    };

    let multi = match &command.on {
        Some(Target::All) => true,
        Some(Target::Many(names)) => {
            names.iter().collect::<std::collections::HashSet<_>>().len() > 1
        }
        None | Some(Target::One(_)) => false,
    };
    let mut call = Call::new(Door::Cli, command.tool, args);
    call.as_principal = command.as_principal;
    if io::stderr().is_terminal() {
        call.events = EventSink::with_events(move |event| err(&render::event(&event, multi)));
    }
    let outcome = run_call(node, router, call, command.on, shutdown).await;
    let reply = match &outcome {
        RouteOutcome::One(Ok(reply)) => Some(reply.clone()),
        _ => None,
    };
    (print_outcome(outcome, command.json), reply)
}

/// Runs a call until it ends. Termination signals (Ctrl-C, SIGTERM, SIGHUP; Ctrl-Break / console
/// close on Windows) cancel the call and wait within a bounded grace so remote work stops and the
/// call reaches the audit log before `router.shutdown()` closes sessions.
async fn run_call(
    node: &Node,
    router: &dyn Router,
    call: Call,
    on: Option<Target>,
    shutdown: CancellationToken,
) -> RouteOutcome {
    let tool_name = call.tool.clone();
    let cancel = call.cancel.clone();
    let running = router.call(node, call, on);
    tokio::pin!(running);
    tokio::select! {
        outcome = &mut running => outcome,
        () = shutdown.cancelled() => {
            cancel.cancel();
            match tokio::time::timeout(SHUTDOWN_GRACE, &mut running).await {
                Ok(outcome) => outcome,
                Err(_) => RouteOutcome::One(Err(ErrorBody::new(
                    ErrorCode::Cancelled,
                    format!("The call to {tool_name} was cancelled by signal."),
                )
                .with_machine(node.name()))),
            }
        }
    }
}

/// Prints what a call came to and returns the exit code it means.
fn print_outcome(outcome: RouteOutcome, json: bool) -> ExitCode {
    let exit_code = if outcome.all_failed() {
        ExitCode::from(FAILED)
    } else {
        ExitCode::SUCCESS
    };
    match outcome {
        RouteOutcome::One(Ok(value)) if wants_json(json) => {
            print_json(&value, json);
            exit_code
        }
        RouteOutcome::One(Ok(value)) => {
            out(&render::value(&value));
            exit_code
        }
        RouteOutcome::One(Err(error)) => failed(&error, json),
        RouteOutcome::Many(results) if wants_json(json) => {
            match RouteOutcome::Many(results).into_wire() {
                Ok(wire) => {
                    print_json(&wire, json);
                    exit_code
                }
                Err(error) => failed(&error, json),
            }
        }
        RouteOutcome::Many(results) => {
            out(&render::fan_out(&results));
            exit_code
        }
    }
}

/// Whether to print JSON: when asked to, and whenever stdout is not a person.
fn wants_json(asked: bool) -> bool {
    asked || !io::stdout().is_terminal()
}

/// Prints JSON on stdout: indented for a person who asked for JSON, one line for a program.
fn print_json<T: Serialize>(value: &T, asked: bool) {
    let text = if asked && io::stdout().is_terminal() {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    };
    match text {
        Ok(text) => out(&format!("{text}\n")),
        Err(error) => err(&format!(
            "legion: the result cannot be written as JSON: {error}\n"
        )),
    }
}

/// Reports a failed call and returns its exit code: the error object on stdout for a program, a
/// readable message on stderr for a person.
fn failed(error: &ErrorBody, json: bool) -> ExitCode {
    if wants_json(json) {
        print_json(error, json);
    } else {
        err(&render::error(error));
    }
    ExitCode::from(FAILED)
}

fn usage_error(error: &UsageError) -> ExitCode {
    err(&format!(
        "legion: {error}\nRun `legion help` to see how it is used.\n"
    ));
    ExitCode::from(USAGE_ERROR)
}

// Written by hand rather than with println!, which panics when the reader has gone away, as it
// has when the output is piped into `head`.
fn out(text: &str) {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn err(text: &str) {
    let _ = io::stderr().lock().write_all(text.as_bytes());
}

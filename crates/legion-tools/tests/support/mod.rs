//! What the `sys` and `exec` tests share: a node under its own temporary `LEGION_HOME`, a runner
//! for tests without the standard harness, and the child processes the tests need.
//!
//! The tests need children that print, read, sleep and start grandchildren, and CI runs them on
//! systems with different programs (no `sh` or `sleep` on Windows, no PowerShell on Linux). So the
//! test binary is its own child: started with `LEGION_TEST_HELPER` set, it plays the part named
//! there instead of running tests. That is also why these tests have no standard harness, which
//! would write its own lines to stdout before a helper could print anything.

#![allow(
    dead_code,
    reason = "each test binary uses the part of the support it needs"
)]

use std::env;
use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use legion_core::proto::{ErrorBody, ErrorCode, EventKind};
use legion_core::{Call, CancellationToken, Door, EventSink, Node, Paths};
use legion_os::procid::{self, ProcessId};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// The variable that turns the test binary into a helper child.
pub const HELPER: &str = "LEGION_TEST_HELPER";

/// One test: its name and its body.
pub type Test = (
    &'static str,
    fn() -> Pin<Box<dyn Future<Output = ()> + Send>>,
);

/// Runs the helper named in `LEGION_TEST_HELPER` when it is set, and otherwise the tests, reading
/// the arguments libtest takes so that `cargo test` and CI drive these binaries like any other.
pub fn main(tests: &[Test]) -> ExitCode {
    if let Ok(mode) = env::var(HELPER) {
        return helper(&mode, env::args().skip(1).collect());
    }
    legion_testkit::main(tests, |test| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(test());
    })
}

/// The parts a helper child can play.
fn helper(mode: &str, args: Vec<String>) -> ExitCode {
    let mut stdout = std::io::stdout();
    match mode {
        // Prints its arguments, one per line, and a line on stderr; exits with LEGION_TEST_EXIT.
        "args" => {
            for arg in &args {
                let _ = writeln!(stdout, "{arg}");
            }
            let _ = writeln!(std::io::stderr(), "to stderr");
            let code = env::var("LEGION_TEST_EXIT")
                .ok()
                .and_then(|code| code.parse::<u8>().ok())
                .unwrap_or(0);
            let _ = stdout.flush();
            return ExitCode::from(code);
        }
        // Copies stdin to stdout.
        "cat" => {
            let mut input = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut input);
            let _ = stdout.write_all(&input);
        }
        // Prints the directory it runs in.
        "cwd" => {
            let cwd = env::current_dir().unwrap();
            let _ = write!(stdout, "{}", cwd.display());
        }
        // Prints the named variable's value.
        "env" => {
            let value = env::var(&args[0]).unwrap_or_default();
            let _ = write!(stdout, "{value}");
        }
        // Runs a node in this process, whose environment the test set, and prints what a command
        // exec.run starts sees of two variables: `<LEGION_TEST_INHERITED>|<TEST_INHERITED>`.
        "exec-env" => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let seen = runtime.block_on(async {
                let fixture = Fixture::new();
                let ran = fixture
                    .call(
                        "exec.run",
                        serde_json::json!({
                            "argv": [this_binary(), "LEGION_TEST_INHERITED", "TEST_INHERITED"],
                            "env": {HELPER: "env-pair"},
                        }),
                    )
                    .await
                    .unwrap();
                ran["stdout"].as_str().unwrap_or_default().to_owned()
            });
            let _ = write!(stdout, "{seen}");
        }
        // Prints the values of two variables, `|` between them.
        "env-pair" => {
            let value = |name: &str| env::var(name).unwrap_or_default();
            let _ = write!(stdout, "{}|{}", value(&args[0]), value(&args[1]));
        }
        // Writes `ok` and the first byte of a two-byte character it never finishes.
        "cut-short" => {
            let _ = stdout.write_all(b"ok\xc3");
        }
        // Writes the given number of bytes to stdout: a start marker, `x`s, an end marker.
        "flood" => {
            let size: usize = args[0].parse().unwrap();
            let middle = size.saturating_sub(10);
            let _ = stdout.write_all(b"START");
            let _ = stdout.write_all(&vec![b'x'; middle]);
            let _ = stdout.write_all(b"END!!");
        }
        // Prints a line, then sleeps the given number of seconds.
        "sleep" => {
            let _ = writeln!(stdout, "sleeping");
            let _ = stdout.flush();
            std::thread::sleep(Duration::from_secs_f64(args[0].parse().unwrap()));
        }
        // Sleeps, ignoring the polite request to stop where there is one (SIGTERM).
        "stubborn" => {
            let _ignoring = ignore_terminate();
            if let Some(ready_path) = args.iter().find_map(|a| a.strip_prefix("--ready=")) {
                write_atomically(Path::new(ready_path), "ready");
            }
            let _ = writeln!(stdout, "sleeping");
            let _ = stdout.flush();
            std::thread::sleep(Duration::from_secs(60));
        }
        // Starts a sleeping grandchild, writes "<own pid> <grandchild pid>" to the given file,
        // then waits for it. With a second argument `stubborn`, both ignore SIGTERM.
        "family" => {
            let stubborn = args.get(1).is_some_and(|mode| mode == "stubborn");
            let _ignoring = stubborn.then(ignore_terminate);
            let mode = if stubborn { "stubborn" } else { "sleep" };
            let mut grandchild = spawn_helper(mode, &["60"]);
            write_processes(Path::new(&args[0]), &[std::process::id(), grandchild.id()]);
            let _ = writeln!(stdout, "started");
            let _ = stdout.flush();
            let _ = grandchild.wait();
        }
        // Spawns a worker thread, writes `[pid, worker_tid]` to the given file (on Linux), and
        // sleeps so tests can verify thread IDs are refused without harming the process.
        "threaded" => {
            let own = std::process::id();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let _ = ready_tx.send(());
                std::thread::sleep(Duration::from_secs(60));
            });
            let _ = ready_rx.recv();
            let worker_tid = find_other_linux_tid(own).unwrap_or(own);
            let ids = json!([own, worker_tid]).to_string();
            write_atomically(Path::new(&args[0]), &ids);
            let _ = writeln!(stdout, "started");
            let _ = stdout.flush();
            std::thread::sleep(Duration::from_secs(60));
            let _ = worker.join();
        }
        other => {
            let _ = writeln!(std::io::stderr(), "no helper called {other}");
            return ExitCode::from(101);
        }
    }
    let _ = stdout.flush();
    ExitCode::SUCCESS
}

/// Makes SIGTERM do nothing to this process, for as long as the returned runtime lives. Windows
/// has no polite request to ignore.
#[cfg(unix)]
fn ignore_terminate() -> Option<tokio::runtime::Runtime> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let signal = runtime.block_on(async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    });
    // Once registered, tokio's handler replaces the default for the life of the process.
    drop(signal);
    Some(runtime)
}

#[cfg(not(unix))]
fn ignore_terminate() -> Option<tokio::runtime::Runtime> {
    None
}

/// The test binary itself, which every helper child runs.
pub fn this_binary() -> String {
    env::current_exe().unwrap().to_string_lossy().into_owned()
}

/// Starts a helper child directly, for tests that need a process they did not start through a
/// tool.
pub fn spawn_helper(mode: &str, args: &[&str]) -> std::process::Child {
    Command::new(this_binary())
        .args(args)
        .env(HELPER, mode)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Find a non-leader Linux kernel thread id in `/proc/self/task` for `own_pid`.
pub fn find_other_linux_tid(own_pid: u32) -> Option<u32> {
    let entries = std::fs::read_dir("/proc/self/task").ok()?;
    for entry in entries.flatten() {
        if let Some(tid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
            && tid != own_pid
        {
            return Some(tid);
        }
    }
    None
}

fn write_atomically(path: &Path, text: &str) {
    let partial = path.with_extension("partial");
    std::fs::write(&partial, text).unwrap();
    std::fs::rename(&partial, path).unwrap();
}

/// Writes down for [`read_written`] which running processes have these ids.
pub fn write_processes(path: &Path, pids: &[u32]) {
    let processes: Vec<ProcessId> = pids
        .iter()
        .map(|&pid| procid::of_pid(pid).unwrap().unwrap())
        .collect();
    write_atomically(path, &json!(processes).to_string());
}

/// Waits until `path` exists and returns what is written in it.
pub async fn read_written<T: DeserializeOwned>(path: &Path) -> T {
    let text = wait_for(Duration::from_secs(60), || {
        std::fs::read_to_string(path).ok()
    })
    .await
    .unwrap_or_else(|| panic!("{} was never written", path.display()));
    serde_json::from_str(&text).unwrap()
}

/// Polls `check` until it returns something or `limit` passes.
pub async fn wait_for<T>(limit: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(found) = check() {
            return Some(found);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Whether this very process is running (a zombie is not). The system gives the id of one that
/// ended to another, so ids alone would take that one for it.
pub fn alive(process: &ProcessId) -> bool {
    procid::is_alive(process)
}

/// Waits a while for a process to be gone.
pub async fn gone(process: &ProcessId) -> bool {
    wait_for(Duration::from_secs(30), || (!alive(process)).then_some(()))
        .await
        .is_some()
}

/// Whether a child that the test has not waited for is running (a zombie is not). Until then its
/// id belongs to no other process.
pub fn child_runs(pid: u32) -> bool {
    matches!(procid::of_pid(pid), Ok(Some(_)))
}

/// The events a call delivered, in order.
#[derive(Clone, Default)]
pub struct Events(Arc<Mutex<Vec<(EventKind, Value)>>>);

impl Events {
    /// A sink that records into this.
    pub fn sink(&self) -> EventSink {
        let events = self.0.clone();
        EventSink::new(move |kind, data| events.lock().unwrap().push((kind, data)))
    }

    /// The text of every event of one kind, joined.
    pub fn text(&self, kind: EventKind) -> String {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen, _)| *seen == kind)
            .filter_map(|(_, data)| data.as_str())
            .collect()
    }
}

/// A node whose configuration and state live in a temporary directory, with `home` under it.
pub struct Fixture {
    /// The temporary directory, removed when the fixture is dropped.
    pub dir: tempfile::TempDir,
    /// The node.
    pub node: Node,
}

impl Fixture {
    /// A node with every built-in tool and no policy file.
    pub fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::new(
            Paths::under(dir.path()).with_home(dir.path().join("home")),
            legion_tools::registry(),
        );
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        Fixture { dir, node }
    }

    /// The home directory `~` stands for.
    pub fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// Writes a configuration file.
    pub fn write_config(&self, name: &str, text: &str) {
        let config = self.dir.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join(name), text).unwrap();
    }

    /// Calls a tool as the owner.
    pub async fn call(&self, tool: &str, args: Value) -> Result<Value, ErrorBody> {
        self.node.call(Call::new(Door::Cli, tool, args)).await
    }

    /// Calls a tool as a principal.
    pub async fn call_as(
        &self,
        principal: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, ErrorBody> {
        let mut call = Call::new(Door::Mcp, tool, args);
        call.as_principal = Some(principal.to_owned());
        self.node.call(call).await
    }

    /// Calls a tool, cancels the call once the family of processes it starts is written down in
    /// `pids`, and checks that they are gone: not after a while, but the moment the call returns.
    pub async fn cancel_family(&self, tool: &str, args: Value, pids: &Path) {
        // The least a tool waits before it gives up on a tree: on Unix a grace and as long again
        // after the kill. Only an answer that late, on a busy machine, may be wrong and is repeated.
        let waits = Duration::from_secs(if cfg!(windows) { 2 } else { 4 });
        for tries in 1.. {
            let cancel = CancellationToken::new();
            let events = Events::default();
            let call = self.call_with(tool, args.clone(), &events, cancel.clone());
            let cancelling = async {
                let family: Vec<ProcessId> = read_written(pids).await;
                let asked = Instant::now();
                cancel.cancel();
                (family, asked)
            };
            let (result, (family, asked)) = tokio::join!(call, cancelling);
            let took = asked.elapsed();
            let left: Vec<&ProcessId> = family.iter().filter(|process| alive(process)).collect();
            let error = result.unwrap_err();
            assert_eq!(error.code, ErrorCode::Cancelled, "{error:?}");
            assert_eq!(family.len(), 2);
            if error.message.contains("stopped") && left.is_empty() {
                return;
            }
            assert!(
                took >= waits && tries < 5,
                "{tool} answered {took:?} after the cancel with {left:?} running: {error:?}"
            );
            std::fs::remove_file(pids).unwrap();
        }
    }

    /// Calls a tool as the owner, recording its events and cancelled by `cancel`.
    pub async fn call_with(
        &self,
        tool: &str,
        args: Value,
        events: &Events,
        cancel: CancellationToken,
    ) -> Result<Value, ErrorBody> {
        let mut call = Call::new(Door::Rpc, tool, args);
        call.events = events.sink();
        call.cancel = cancel;
        self.node.call(call).await
    }
}
